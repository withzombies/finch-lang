//! `*_tests.finch` files in a package: what a test run and a build see.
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

fn succeeds(dir: &Path, args: &[&str]) -> String {
    let (ok, text) = finch(dir, args);
    assert!(ok, "{args:?}: {text}");
    text
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

const TESTS: &str = "import kit

func signedIn() -> kit.Browser { kit.open() }

@Test
func startsWithoutCookies() { #expect(signedIn().cookies + visits() == 1) }
";

#[test]
fn a_helper_of_the_tests_uses_a_development_dependency() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write(
        root,
        "kit/finch.toml",
        "[package]\nname = \"kit\"\nversion = \"0.1.0\"\n",
    );
    write(
        root,
        "kit/src/lib.finch",
        "pub struct Browser { pub let cookies: Int }\npub func open() -> Browser { Browser(cookies: 0) }\n",
    );
    write(
        root,
        "app/finch.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dev-dependencies]\nkit = { path = \"../kit\" }\n",
    );
    let main = "func visits() -> Int { 1 }\nfunc main() { print(visits()) }\n";
    write(root, "app/src/main.finch", main);
    write(root, "app/src/pages_tests.finch", TESTS);
    let app = root.join("app");
    for profile in [&[][..], &["--release"]] {
        let run = |command| succeeds(&app, &[&[command], profile].concat());
        assert!(run("test").contains("startsWithoutCookies"));
        assert!(run("run").contains('1'));
    }

    // A build reads neither a new helper nor a mistake in it.
    let broken = format!("{TESTS}\nfunc broken() -> Int {{ \"text\" }}\n");
    write(root, "app/src/pages_tests.finch", &broken);
    let build = succeeds(&app, &["build", "-v"]);
    assert!(build.contains("Fresh app"), "{build}");
    succeeds(&app, &["check"]);
    let (ok, text) = finch(&app, &["test"]);
    assert!(!ok && text.contains("E0371"), "{text}");

    // Ordinary code cannot use a helper, and hears why.
    write(root, "app/src/pages_tests.finch", TESTS);
    write(
        root,
        "app/src/more.finch",
        "func more() { _ = signedIn() }\n",
    );
    for command in ["check", "build", "test"] {
        let (ok, text) = finch(&app, &[command]);
        assert!(!ok, "{command}: {text}");
        assert!(text.contains("`signedIn` exists only for tests"), "{text}");
        assert!(text.contains("declared in `pages_tests.finch`"), "{text}");
    }
}
