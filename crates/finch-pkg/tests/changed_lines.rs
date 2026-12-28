//! `--changed <branch>` of `finch test --coverage` and `finch mutate`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::fs;
use std::path::Path;
use std::process::Command;

use support::{MANIFEST, Ran, after_tests as list, finch, package, write};
use tempfile::TempDir;

/// Run git without the settings of whoever runs the tests.
fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {error}");
}

fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "--all"]);
    git(dir, &["commit", "--quiet", "-m", message]);
}

/// Everything after the name of the branch.
fn coverage(dir: &Path, more: &[&str]) -> Ran {
    let args = [&["--coverage", "--changed", "main"], more].concat();
    finch(dir, "test", &args)
}

const OLD: &str = "pub func old(_ a: Int) -> Int {
    if a > 1 { return 1 }
    if a > 2 { return 2 }
    return 3
}

pub func kept(_ a: Int) -> Int {
    let b = a
    let c = b
    return c
}

@Test
func oldIsOne() { #expect(old(2) == 1) }
";

/// A repository with a package in one of its folders and a branch that it is on.
fn repository() -> (TempDir, std::path::PathBuf) {
    let root = TempDir::new().unwrap();
    let app = root.path().join("packages/my app");
    write(&app, &[MANIFEST, ("src/lib.finch", OLD)]);
    let half = "pub func half(_ a: Int) -> Int {\n    return a / 2\n}\n\npub func third(_ a: Int) -> Int {\n    return a / 3\n}\n";
    write(&app, &[("src/numbers/half.finch", half)]);
    // A file of another folder comes to the package later.
    let moved = half.replace("half", "ninth").replace("third", "tenth");
    write(
        root.path(),
        &[("shared/ninth.finch", &moved), (".gitignore", "target/\n")],
    );
    git(root.path(), &["init", "--quiet", "--initial-branch=main"]);
    commit(root.path(), "Begin");
    git(root.path(), &["checkout", "--quiet", "-b", "mine"]);
    (root, app)
}

#[test]
fn a_branch_without_changes_has_an_empty_list() {
    let (_root, app) = repository();
    let ran = coverage(&app, &["--deny-untested"]);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    assert_eq!(
        list(&ran),
        "app: no changed line has code that a test could reach\n"
    );
}

#[test]
fn only_places_on_lines_that_differ_are_listed() {
    let (root, app) = repository();
    let lib = app.join("src/lib.finch");
    // Committed on this branch.
    let text = OLD.replace("if a > 2 { return 2 }", "if a > 5 { return 5 }");
    fs::write(&lib, &text).unwrap();
    commit(root.path(), "Five");
    // Later on the other branch, which is no change of this one.
    git(root.path(), &["checkout", "--quiet", "main"]);
    write(
        root.path(),
        &[(
            "packages/my app/src/lib.finch",
            &OLD.replace("let c = b", "let c = b + 1"),
        )],
    );
    commit(root.path(), "More on main");
    git(root.path(), &["checkout", "--quiet", "mine"]);
    // Not committed, and one line in a function that no test calls.
    fs::write(&lib, text.replace("let b = a", "let b = a + 1")).unwrap();
    // Renamed with one other line, moved here from another folder, and new.
    let source = app.join("src/numbers");
    git(&source, &["mv", "half.finch", "\"half\" ä.finch"]);
    let half = fs::read_to_string(source.join("\"half\" ä.finch")).unwrap();
    fs::write(
        source.join("\"half\" ä.finch"),
        half.replace("a / 3", "a / 4"),
    )
    .unwrap();
    fs::rename(
        root.path().join("shared/ninth.finch"),
        source.join("ninth.finch"),
    )
    .unwrap();
    git(
        root.path(),
        &["add", "--all", "shared", "packages/my app/src/numbers"],
    );
    write(
        &app,
        &[("src/new/a.finch", "pub func one() -> Int { 1 }\n")],
    );

    let ran = coverage(&app, &[]);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    let expected = "src/lib.finch
  3-4   `if a > 1`  the condition is always true
  7-11  func kept   no test calls it
src/new/a.finch
  1  func one  no test calls it
src/numbers/\"half\" ä.finch
  5-7  func third  no test calls it

app: 4 places that no test reaches, of 6 on changed lines
";
    assert_eq!(list(&ran), expected);
    let denied = coverage(&app, &["--deny-untested"]);
    assert_eq!((denied.code, list(&denied)), (Some(1), expected));

    // The settings of a person change nothing.
    for (name, value) in [
        ("diff.noprefix", "true"),
        ("diff.renames", "false"),
        ("diff.context", "9"),
        ("diff.interHunkContext", "9"),
        ("color.ui", "always"),
        ("diff.external", "false"),
    ] {
        git(root.path(), &["config", name, value]);
    }
    assert_eq!(list(&coverage(&app, &[])), expected);

    // Nobody noticed that `3` is another number here, and that is old code.
    let mutate = finch(&app, "mutate", &["--changed", "main", "--all"]);
    assert_eq!(mutate.code, Some(0), "{}", mutate.err);
    let lines: Vec<_> = mutate
        .out
        .lines()
        .filter(|line| line.starts_with("src"))
        .collect();
    assert!(!lines.is_empty(), "{}", mutate.out);
    for line in lines {
        let known = [
            "src/lib.finch:3:",
            "src/lib.finch:8:",
            "src/numbers/\"half\" ä.finch:6:",
        ];
        assert!(known.iter().any(|start| line.starts_with(start)), "{line}");
    }
}

#[test]
fn a_comparison_that_is_not_possible_is_an_error_before_the_tests_run() {
    let refuses = |dir: &Path, branch: &str, why: &str| {
        for command in [&["test", "--coverage"][..], &["mutate"]] {
            let args = [&command[1..], &["--changed", branch]].concat();
            let ran = finch(dir, command[0], &args);
            assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
            assert_eq!(ran.out, "");
            let start = format!("error: cannot compare with `--changed {branch}`: ");
            assert!(ran.err.starts_with(&start), "{}", ran.err);
            assert!(ran.err.contains(why), "{}", ran.err);
        }
    };
    let alone = package(&[("src/lib.finch", OLD)]);
    refuses(alone.path(), "main", "is in no git repository");
    git(alone.path(), &["init", "--quiet", "--initial-branch=main"]);
    refuses(alone.path(), "main", "has no commit yet");
    let (root, app) = repository();
    refuses(&app, "maim", "git knows no branch or commit of this name");
    refuses(
        &app,
        "--output=x",
        "git knows no branch or commit of this name",
    );
    git(root.path(), &["checkout", "--quiet", "--orphan", "other"]);
    commit(root.path(), "Begin again");
    refuses(&app, "main", "it has no commit in common");
}

#[test]
fn an_option_without_coverage_names_what_is_missing() {
    let app = package(&[("src/lib.finch", OLD)]);
    for option in [
        &["--changed", "main"][..],
        &["--deny-untested"],
        &["--lcov", "a.info"],
    ] {
        let ran = finch(app.path(), "test", option);
        assert_ne!(ran.code, Some(0));
        let expected = format!("`{}` needs `--coverage`", option[0]);
        assert!(ran.err.contains(&expected), "{}", ran.err);
    }
    let all = finch(app.path(), "test", &["--coverage", "--deny-untested"]);
    assert_eq!(all.code, Some(1), "{}{}", all.out, all.err);
}
