//! Constants of another package: private names, and a value that changes
//! while the build cache is full.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn finch(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_finch"))
        .current_dir(dir)
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("start finch")
}

fn write(root: &Path, file: &str, contents: &str) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn packages(root: &Path) {
    write(
        root,
        "birds/finch.toml",
        "[package]\nname = \"birds\"\nversion = \"0.1.0\"\n",
    );
    write(
        root,
        "app/finch.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nbirds = { path = \"../birds\" }\n",
    );
}

fn output(root: &Path, args: &[&str]) -> String {
    let out = finch(&root.join("app"), args);
    assert!(
        out.status.success(),
        "{args:?}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Run, change `file`, and run again with the cache of the first run.
fn before_and_after(root: &Path, file: &str, old: &str, new: &str, before: &str, after: &str) {
    assert_eq!(output(root, &["run"]), before);
    assert_eq!(output(root, &["run"]), before);
    let path = root.join(file);
    let source = fs::read_to_string(&path).unwrap();
    assert!(source.contains(old));
    fs::write(&path, source.replace(old, new)).unwrap();
    assert_eq!(output(root, &["run"]), after);
    assert_eq!(output(root, &["run", "--release"]), after);
}

#[test]
fn a_default_keeps_its_private_names_and_follows_a_change() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    packages(root);
    write(
        root,
        "birds/src/lib.finch",
        r#"
struct Secret: Debug { let code: Int = hidden }
let hidden = 41
pub let shared = hidden + 1
pub let name = "wren" + "s"
pub let title: String? = nil
pub struct Nest: Debug {
    pub let sizes: [Int] = [hidden, 2]
    let secret: Secret = Secret()
}
pub func open(sizes: [Int] = [hidden, 3], nest: Nest = Nest()) -> String {
    f"{sizes!r} {nest!r}"
}
"#,
    );
    write(
        root,
        "app/src/main.finch",
        r#"
import birds
let twice = birds.shared * 2
let label = (birds.title ?? birds.name) + "!"
struct Mine: Debug { let nest: birds.Nest = birds.Nest(sizes: [birds.shared]) }
func main() {
    print(birds.open())
    print(f"{Mine()!r} {twice} {label}")
}
"#,
    );
    let shown = |n: i32| {
        format!(
            "[{n}, 3] Nest(sizes: [{n}, 2], secret: Secret(code: {n}))\n\
             Mine(nest: Nest(sizes: [{}], secret: Secret(code: {n}))) {} wrens!\n",
            n + 1,
            (n + 1) * 2
        )
    };
    before_and_after(
        root,
        "birds/src/lib.finch",
        "hidden = 41",
        "hidden = 7",
        &shown(41),
        &shown(7),
    );

    write(
        root,
        "app/src/main.finch",
        "import birds\nlet mine = birds.hidden\nfunc main() { print(mine) }\n",
    );
    let out = finch(&root.join("app"), &["check"]);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        error.contains("binding `birds.hidden` is private"),
        "{error}"
    );
    assert!(!error.contains("E0405"), "{error}");
}

#[test]
fn a_constant_of_a_type_and_a_payload_default_follow_a_change() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    packages(root);
    write(
        root,
        "birds/src/lib.finch",
        r#"
let hidden = 41
pub struct Bird: Debug { pub let weight: Int }
impl Bird {
    pub static let heaviest = Bird(weight: hidden)
    static let secret = 1
}
pub enum Move: Debug { case fly(to: Int = hidden, by: Bird = Bird.heaviest); case rest }
"#,
    );
    write(
        root,
        "app/src/main.finch",
        r#"
import birds
struct Nest: Debug { let bird: birds.Bird = birds.Bird.heaviest; let next: birds.Move = .fly(to: 1) }
func main() { print(f"{birds.Bird.heaviest!r} {birds.Move.fly()!r} {Nest()!r}") }
"#,
    );
    let shown = |n: i32| {
        let bird = format!("Bird(weight: {n})");
        format!("{bird} Move.fly({n}, {bird}) Nest(bird: {bird}, next: Move.fly(1, {bird}))\n")
    };
    before_and_after(
        root,
        "birds/src/lib.finch",
        "hidden = 41",
        "hidden = 7",
        &shown(41),
        &shown(7),
    );

    write(
        root,
        "app/src/main.finch",
        "import birds\nfunc main() { print(birds.Bird.secret) }\n",
    );
    let out = finch(&root.join("app"), &["check"]);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        error.contains("constant `Bird.secret` is private"),
        "{error}"
    );
}

/// The cause can stand in a module that is checked before or after the others,
/// in a dependency, or in a test. Each command shows it, and only it.
#[test]
fn one_error_is_shown_wherever_the_cause_is() {
    const FINE: &str = "pub let root = 1\n";
    const FAILS: &str = "pub let root = 1 / 0\n";
    for (cause, commands) in [
        (
            "birds/src/lib.finch",
            &["check", "build", "test", "lint"][..],
        ),
        ("app/src/aa/root.finch", &["check", "build", "test", "lint"]),
        ("app/src/zz/root.finch", &["check", "build", "test", "lint"]),
        ("app/src/root_tests.finch", &["test"]),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        packages(root);
        for file in [
            "birds/src/lib.finch",
            "app/src/aa/root.finch",
            "app/src/zz/root.finch",
            "app/src/root_tests.finch",
        ] {
            write(root, file, if file == cause { FAILS } else { FINE });
        }
        write(
            root,
            "app/src/mm/sums.finch",
            "import app.aa\nimport app.zz\nimport birds\n\
             pub let sum = aa.root + zz.root + birds.root\n",
        );
        write(
            root,
            "app/src/main.finch",
            "import app.mm\nstruct Nest { let eggs: Int = mm.sum }\n\
             func count(_ n: Int = mm.sum, nest: Nest = Nest()) -> Int { n + nest.eggs }\n\
             func main() { print(count()) }\n",
        );
        write(
            root,
            "app/src/main_tests.finch",
            "@Test import app.mm\nlet twice = root * 2 + mm.sum\n\
             @Test func adds() { assert(count() == twice) }\n",
        );
        for command in commands {
            let out = finch(&root.join("app"), &[command]);
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{cause} {command}");
            assert_eq!(
                error.matches("error[").count(),
                1,
                "{cause} {command}\n{error}"
            );
            assert!(error.contains("constant expression: `1 / 0`"), "{error}");
            assert!(error.contains(&format!("{cause}:1:16")), "{error}");
        }
    }
}
