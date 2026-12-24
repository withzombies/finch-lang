//! Packages with Rust parts of their own.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn finch(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_finch"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run finch")
}

fn stdout(out: &Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn package(root: &Path, name: &str, rest: &str) {
    let manifest = format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{rest}");
    write(root, &format!("{name}/finch.toml"), &manifest);
}

/// A Finch package with a Rust crate beside its sources.
fn wrapper(root: &Path, name: &str, alias: &str, rust: &str, finch: &str) {
    package(
        root,
        name,
        &format!("[rust.{alias}]\ncrate = \"{name}_rs\"\npath = \"rust\"\nexports = \"*\"\n"),
    );
    write(
        root,
        &format!("{name}/rust/Cargo.toml"),
        &format!(
            "[package]\nname = \"{name}_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n"
        ),
    );
    write(root, &format!("{name}/rust/src/lib.rs"), rust);
    write(root, &format!("{name}/src/lib.finch"), finch);
}

/// A crate whose type has the same name and methods in each package.
fn counter(step: u32) -> String {
    format!(
        "pub struct Counter {{ value: i64 }}
impl Counter {{
    pub fn new() -> Self {{ Self {{ value: 0 }} }}
    pub fn bump(&mut self) -> i64 {{ self.value += {step}; self.value }}
}}
pub fn number() -> i64 {{ {step} }}
"
    )
}

const COUNTS: &str = "import native

pub func number() -> Int { native.number() }
pub func twice() -> Int {
    let counters = [native.Counter.new()]
    _ = counters[0].bump()
    return counters[0].bump()
}
";

#[test]
fn packages_can_use_one_alias_for_different_rust_parts() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    for (name, step) in [("one", 1), ("two", 20), ("three", 300)] {
        wrapper(root, name, "native", &counter(step), COUNTS);
    }
    package(
        root,
        "app",
        "[dependencies]\none = { path = \"../one\" }\ntwo = { path = \"../two\" }\nthree = { path = \"../three\" }\n",
    );
    let main = "import one\nimport two\nimport three\nfunc main() {
    print(f\"{one.number()} {two.number()} {three.number()}\")
    print(f\"{one.twice()} {two.twice()} {three.twice()}\")
}\n";
    write(root, "app/src/main.finch", main);
    let app = root.join("app");
    for args in [&["run"][..], &["run", "--release"]] {
        assert_eq!(stdout(&finch(&app, args)), "1 20 300\n2 40 600", "{args:?}");
    }

    // The alias still belongs to the packages that declare it.
    write(
        root,
        "app/src/main.finch",
        &format!("import native\n{main}"),
    );
    let refused = finch(&app, &["check"]);
    assert!(!refused.status.success());
    let text = String::from_utf8_lossy(&refused.stderr);
    assert!(text.contains("Rust module `native` is private"), "{text}");
}

#[test]
fn a_private_alias_does_not_hide_a_library_module() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    wrapper(
        root,
        "one",
        "math",
        "pub fn number() -> i64 { 7 }\n",
        "import math\npub func number() -> Int { math.number() }\n",
    );
    package(root, "app", "[dependencies]\none = { path = \"../one\" }\n");
    write(
        root,
        "app/src/main.finch",
        "import math\nimport one\nfunc main() { print(f\"{one.number()} {math.gcd(12, 18)}\") }\n",
    );
    assert_eq!(stdout(&finch(&root.join("app"), &["run"])), "7 6");
}

#[test]
fn a_changed_rust_part_only_links_again() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    wrapper(root, "app", "native", "pub fn number() -> i64 { 1 }\n", "");
    fs::remove_file(root.join("app/src/lib.finch")).unwrap();
    let main = "import native\nfunc main() { print(native.number()) }\n";
    write(root, "app/src/main.finch", main);
    let app = root.join("app");
    for (release, dir) in [(false, "debug"), (true, "release")] {
        let run = || {
            let args: &[&str] = if release {
                &["run", "--release"]
            } else {
                &["run"]
            };
            let out = finch(&app, args);
            (
                stdout(&out),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };
        write(
            root,
            "app/rust/src/lib.rs",
            "pub fn number() -> i64 { 1 }\n",
        );
        let (first, log) = run();
        assert_eq!(first, "1");
        assert!(log.contains("Compiling app"), "{log}");
        write(
            root,
            "app/rust/src/lib.rs",
            "pub fn number() -> i64 { 2 }\n",
        );
        let (second, log) = run();
        assert_eq!(second, "2");
        assert!(log.contains("Linking app"), "{log}");
        assert!(!log.contains("Compiling app"), "{log}");

        // An object from another build must not be linked.
        let object = app.join("target").join(dir).join("deps/app.finch.o");
        fs::write(&object, b"not an object").unwrap();
        write(
            root,
            "app/rust/src/lib.rs",
            "pub fn number() -> i64 { 3 }\n",
        );
        assert_eq!(run().0, "3");

        // A changed source or a changed Rust signature needs the compiler.
        write(
            root,
            "app/src/main.finch",
            &main.replace(".number()", ".number() + 10"),
        );
        assert_eq!(run().0, "13");
        write(
            root,
            "app/rust/src/lib.rs",
            "pub fn number() -> bool { true }\n",
        );
        write(root, "app/src/main.finch", main);
        assert_eq!(run().0, "true");
    }
}

#[test]
fn keys_without_an_effect_are_refused() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    package(root, "bird", "");
    write(root, "bird/src/lib.finch", "pub func legs() -> Int { 2 }\n");
    write(
        root,
        "app/src/main.finch",
        "import bird\nfunc main() { print(bird.legs()) }\n",
    );
    for (key, name) in [
        ("version = \"0.1.0\"", "`version = \"0.1.0\"`"),
        ("features = [\"none\"]", "`features`"),
    ] {
        for table in ["dependencies", "dev-dependencies"] {
            package(
                root,
                "app",
                &format!("[{table}]\nbird = {{ path = \"../bird\", {key} }}\n"),
            );
            let out = finch(&root.join("app"), &["check"]);
            let text = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{key}");
            assert!(text.contains(name) && text.contains("`bird`"), "{text}");
        }
    }
    package(
        root,
        "app",
        "[dependencies]\nbird = { path = \"../bird\" }\n",
    );
    assert_eq!(stdout(&finch(&root.join("app"), &["run"])), "2");
}
