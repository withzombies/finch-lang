//! `tests/support/` is shared by the files directly in `tests/`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

/// Whether `finch ARGS` succeeded, and everything that it printed.
fn finch(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_finch"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run finch");
    let text = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8(text).unwrap())
}

const FILES: [(&str, &str); 7] = [
    (
        "kit/finch.toml",
        "[package]\nname = \"kit\"\nversion = \"0.1.0\"\n",
    ),
    (
        "kit/src/lib.finch",
        "pub struct Browser { pub let cookies: Int }\npub func open() -> Browser { Browser(cookies: 0) }\n",
    ),
    (
        "app/finch.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dev-dependencies]\nkit = { path = \"../kit\" }\n",
    ),
    ("app/src/lib.finch", "pub func visits() -> Int { 1 }\n"),
    (
        "app/tests/support/browsing.finch",
        "import app
import kit

pub func signedIn() -> kit.Browser { kit.open() }
pub func checkVisits(_ n: Int) { #expect(app.visits() == n) }
",
    ),
    (
        "app/tests/support/birds/names.finch",
        "pub func wren() -> String { \"Wren\" }\n",
    ),
    (
        "app/tests/pages.finch",
        "import support
import support.birds

@Test
func startsWithoutCookies() {
    support.checkVisits(1)
    #expect(support.signedIn().cookies == 0 && birds.wren() == \"Wren\")
}
",
    ),
];

fn project() -> TempDir {
    let tmp = TempDir::new().unwrap();
    for (path, text) in FILES {
        write(tmp.path(), path, text);
    }
    tmp
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn every_file_in_tests_can_use_the_shared_helpers() {
    let tmp = project();
    let app = tmp.path().join("app");
    write(
        &app,
        "tests/visits.finch",
        "import support\n\n@Test\nfunc countsOne() { support.checkVisits(1) }\n\n@Test\nfunc countsTwo() { support.checkVisits(2) }\n",
    );
    let (ok, text) = finch(&app, &["test"]);
    assert!(!ok, "{text}");
    assert!(text.contains("test startsWithoutCookies ... ok"), "{text}");
    assert!(text.contains("test countsOne ... ok"), "{text}");
    assert!(text.contains("test countsTwo ... FAILED"), "{text}");
    assert!(text.contains("visits.finch:7 in countsTwo"), "{text}");
    // The helpers are no suite.
    assert_eq!(text.matches("Running tests/").count(), 2, "{text}");
    let (ok, text) = finch(&app, &["test", "--release", "--test", "pages"]);
    assert!(ok, "{text}");
}

#[test]
fn only_the_tests_see_the_helpers() {
    let tmp = project();
    let app = tmp.path().join("app");
    write(
        &app,
        "tests/support/broken.finch",
        "func wrong() -> Int { \"\" }\n",
    );
    let (ok, text) = finch(&app, &["check"]);
    assert!(ok, "a build does not read them: {text}");
    let (ok, text) = finch(&app, &["test"]);
    assert!(!ok && text.contains("broken.finch:1:"), "{text}");

    let tmp = project();
    let app = tmp.path().join("app");
    write(
        &app,
        "src/lib.finch",
        "import support\npub func visits() -> Int { support.signedIn().cookies }\n",
    );
    let (ok, text) = finch(&app, &["check"]);
    assert!(!ok && text.contains("lib.finch:1:"), "{text}");
}

#[test]
fn a_test_among_the_helpers_is_refused() {
    let tmp = project();
    let app = tmp.path().join("app");
    write(
        &app,
        "tests/support/birds/lost.finch",
        "@Test\nfunc nobodyRunsThis() { #expect(true) }\n",
    );
    let (ok, text) = finch(&app, &["test"]);
    assert!(!ok, "{text}");
    assert!(
        text.contains("error[E0239]: a test cannot stand in `tests/support/`"),
        "{text}"
    );
    assert!(text.contains("lost.finch:"), "{text}");
}

#[test]
fn a_package_with_the_same_name_is_refused() {
    let tmp = project();
    let root = tmp.path();
    let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dev-dependencies]\nsupport = { path = \"../kit\" }\n";
    write(root, "app/finch.toml", manifest);
    let app = root.join("app");
    let (ok, text) = finch(&app, &["test"]);
    assert!(!ok, "{text}");
    assert!(
        text.contains("finch.toml: the name `support` is taken"),
        "{text}"
    );

    // Without the folder the name is free.
    fs::remove_dir_all(app.join("tests/support")).unwrap();
    write(
        &app,
        "tests/pages.finch",
        "import support\n\n@Test\nfunc opens() { #expect(support.open().cookies == 0) }\n",
    );
    let (ok, text) = finch(&app, &["test"]);
    assert!(ok, "{text}");
}
