//! `finch fuzz` as a person uses it, and what `finch test` does with its files.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::fs;
use std::path::Path;

use support::{Ran, finch, package};

/// Chance alone needs far too many tries for the text, and so many tries for the sum
/// that no usual run finds it.
const BIRDS: &str = r#"import testing

pub func weight(_ text: String) -> Int {
    if text.hasPrefix("wren") {
        if text.hasSuffix("!") { return 7 }
        return 2
    }
    return 1
}

@Test
func weighsLittle(_ draw: testing.Draw) {
    #expect(weight(draw.text(upTo: 9)) < 7)
}

@Test
func isAText(_ draw: testing.Draw) {
    #expect(weight(draw.text(upTo: 9)) > 0)
}
"#;

fn fuzz(dir: &Path, args: &[&str]) -> Ran {
    finch(dir, "fuzz", args)
}

fn everything(ran: &Ran) -> String {
    format!("{}{}", ran.out, ran.err)
}

#[test]
fn a_failure_is_found_made_small_saved_and_run_again() {
    let app = package(&[("src/lib.finch", BIRDS)]);
    let saved = app.path().join("tests/failures/lib/weighsLittle-1.txt");
    let test = |args: &[&str]| finch(app.path(), "test", args);
    assert_eq!(test(&[]).code, Some(0));

    let ran = fuzz(app.path(), &["--seed", "1", "--tries", "300000"]);
    assert_eq!(ran.code, Some(1), "{}", everything(&ran));
    assert!(
        ran.out
            .contains("Saved as tests/failures/lib/weighsLittle-1.txt"),
        "{}",
        ran.out
    );
    assert!(
        ran.out.contains("test isAText ... nothing found."),
        "{}",
        ran.out
    );
    let text = fs::read_to_string(&saved).unwrap();
    assert!(text.contains("text up to 9: \"wren!\""), "{text}");

    // The usual run has it as a case of its own, and a later search does not repeat it.
    let ran = test(&[]);
    assert_eq!(ran.code, Some(1), "{}", everything(&ran));
    assert!(
        ran.out.contains("tests/failures/lib/weighsLittle-1.txt"),
        "{}",
        ran.out
    );
    let again = fuzz(
        app.path(),
        &["--seed", "2", "--tries", "2000", "weighsLittle"],
    );
    assert_eq!(again.code, Some(1), "{}", everything(&again));
    assert!(!again.out.contains("found:"), "{}", again.out);

    // The repair makes it an ordinary case that passes.
    let repaired = BIRDS.replace("return 7", "return 3");
    fs::write(app.path().join("src/lib.finch"), &repaired).unwrap();
    let ran = test(&["--deny-skips"]);
    assert_eq!(ran.code, Some(0), "{}", everything(&ran));

    // It no longer fits when the test draws something else.
    let other = repaired.replace(
        "weight(draw.text(upTo: 9)) < 7",
        "draw.int(in: 0...5) < 7 && weight(draw.text(upTo: 9)) < 7",
    );
    assert_ne!(other, repaired);
    fs::write(app.path().join("src/lib.finch"), other).unwrap();
    let ran = test(&[]);
    assert_eq!(ran.code, Some(0), "{}", everything(&ran));
    assert!(
        everything(&ran).contains("tests/failures/lib/weighsLittle-1.txt:"),
        "{}",
        everything(&ran)
    );
    assert_eq!(test(&["--deny-skips"]).code, Some(1));
    assert!(saved.exists());
}

#[test]
fn a_file_of_a_test_that_is_gone_is_skipped() {
    let app = package(&[
        ("src/lib.finch", BIRDS),
        (
            "tests/failures/lib/old-1.txt",
            "finch failure 1\nint 0...5: 3\n",
        ),
    ]);
    let ran = finch(app.path(), "test", &[]);
    assert_eq!(ran.code, Some(0), "{}", everything(&ran));
    assert!(ran.out.contains("old"), "{}", ran.out);
    assert_eq!(
        finch(app.path(), "test", &["--deny-skips"]).code,
        Some(1),
        "{}",
        ran.out
    );
}

/// A trap, a loop without an end and too much memory are failures as well.
#[test]
fn every_way_to_fail_is_found_and_saved() {
    let source = r#"import testing

@Test
func stops(_ draw: testing.Draw) {
    let birds = draw.list(upTo: 4) { draw.int(in: 0...9) }
    let first = birds[0]
    #expect(first < 10)
}

@Test
func neverEnds(_ draw: testing.Draw) {
    var left = draw.int(in: 0...9)
    while left != 0 { left = if left == 4 { 4 } else { left - 1 } }
}

@Test
func takesTooMuch(_ draw: testing.Draw) {
    let count = draw.int(in: 0...9)
    let bytes = Array<UInt8>(repeating: 1, count: if count > 5 { 200000000 } else { 1 })
    #expect(bytes.count > 0)
}
"#;
    let app = package(&[("src/lib.finch", source)]);
    let args = [
        "--seed", "1", "--tries", "5000", "--limit", "500ms", "--memory", "64MiB",
    ];
    let ran = fuzz(app.path(), &args);
    assert_eq!(ran.code, Some(1), "{}", everything(&ran));
    let choices = |test: &str| {
        let file = format!("tests/failures/lib/{test}-1.txt");
        let file = app.path().join(file);
        fs::read_to_string(file).unwrap_or_else(|_| panic!("{test}: {}", everything(&ran)))
    };
    assert!(choices("stops").contains("end"));
    assert!(choices("neverEnds").contains("int 0...9: 4"));
    assert!(choices("takesTooMuch").contains("int 0...9: 6"));
}

#[test]
fn a_name_without_a_drawing_test_is_an_error() {
    let source = "@Test\nfunc plain() { #expect(1 + 1 == 2) }\n";
    let app = package(&[("src/lib.finch", source)]);
    for args in [&[][..], &["other"]] {
        let ran = fuzz(app.path(), args);
        assert_eq!(ran.code, Some(1), "{}", everything(&ran));
        assert!(ran.err.contains("testing.Draw"), "{}", ran.err);
    }
}

/// A program with counters is another one. The usual one stays as it was.
#[test]
fn the_usual_tests_do_not_know_of_counters() {
    let app = package(&[("src/lib.finch", BIRDS)]);
    let test = || finch(app.path(), "test", &["--release"]);
    assert!(test().err.contains("Compiling"));
    fuzz(app.path(), &["--tries", "100", "isAText"]);
    assert!(!test().err.contains("Compiling"));
}

/// `finch mutate` notices a change with a saved failure too.
#[test]
fn a_saved_failure_notices_changes() {
    let app = package(&[
        ("src/lib.finch", BIRDS),
        (
            "tests/failures/lib/weighsLittle-1.txt",
            "finch failure 1\ntext up to 9: \"wren\"\n",
        ),
    ]);
    let ran = finch(app.path(), "mutate", &[]);
    assert_eq!(ran.code, Some(0), "{}", everything(&ran));
}
