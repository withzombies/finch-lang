#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn lint(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_finch"))
        .current_dir(root)
        .env("NO_COLOR", "1")
        .arg("lint")
        .args(args)
        .output()
        .unwrap()
}

fn success(out: &Output) -> String {
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{msg}");
    msg.to_string()
}

#[test]
fn lint_list_preview_and_fix_in_a_folder_with_spaces() {
    let dir = tempfile::Builder::new()
        .prefix("finch lint ")
        .tempdir()
        .unwrap();
    let root = dir.path();
    let path = root.join("test.finch");
    let src = "func main() {\n    var pair = (1, 2)\n    let x = pair.0\n    let y = pair.1\n    print(x + y)\n}\n";
    fs::write(&path, src).unwrap();
    let catalog = lint(root, &["--list"]);
    success(&catalog);
    assert!(String::from_utf8_lossy(&catalog.stdout).contains("prefer-tuple-destructuring"));
    assert!(success(&lint(root, &["test.finch"])).contains("L0001"));
    let preview = success(&lint(root, &["--dry-run", "--fix", "test.finch"]));
    assert!(preview.contains("+    let (x, y) = (1, 2)"), "{preview}");
    assert_eq!(fs::read_to_string(&path).unwrap(), src);
    let out = lint(root, &["--fix", "--deny-warnings", "test.finch"]);
    assert!(success(&out).contains("Applied 2 fixes across 1 file"));
    let after = fs::read_to_string(&path).unwrap();
    assert!(after.contains("let (x, y) = (1, 2)"));
    assert!(success(&lint(root, &["--fix", "test.finch"])).contains("Applied 0 fixes"));
    assert_eq!(fs::read_to_string(&path).unwrap(), after);
}

#[test]
fn validate_the_whole_workspace_before_writing_and_respect_package_selection() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("finch.toml"),
        "[workspace]\nmembers = [\"alpha\", \"beta\"]\n",
    )
    .unwrap();
    let source = "func main() {\n    var count = 1\n    print(count)\n}\n";
    for pkg in ["alpha", "beta"] {
        let folder = root.join(pkg);
        fs::create_dir_all(folder.join("src")).unwrap();
        fs::write(
            folder.join("finch.toml"),
            format!("[package]\nname = \"{pkg}\"\nversion = \"0.1.0\"\n"),
        )
        .unwrap();
        fs::write(folder.join("src/main.finch"), source).unwrap();
    }
    let alpha = root.join("alpha/src/main.finch");
    let beta = root.join("beta/src/main.finch");
    fs::write(&beta, "func main() { print(noSuchValue) }").unwrap();
    let bad = lint(root, &["--fix", "--workspace"]);
    assert!(!bad.status.success());
    assert_eq!(fs::read_to_string(&alpha).unwrap(), source);
    fs::write(&beta, source).unwrap();
    success(&lint(root, &["--fix", "-p", "alpha", "-Dwarnings"]));
    assert!(fs::read_to_string(&alpha).unwrap().contains("let count"));
    assert_eq!(fs::read_to_string(&beta).unwrap(), source);
    success(&lint(root, &["--fix", "--workspace", "--allow", "L0001"]));
    assert_eq!(fs::read_to_string(&beta).unwrap(), source);
    success(&lint(root, &["--fix", "--workspace", "--deny-warnings"]));
    assert!(fs::read_to_string(&beta).unwrap().contains("let count"));
}

#[test]
fn unresolved_warnings_still_fail_strict_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.finch");
    fs::write(
        &path,
        "func main() {\n    var a = 1\n    print(a == a)\n}\n",
    )
    .unwrap();
    let out = lint(dir.path(), &["--fix", "-D", "warnings", "run.finch"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("L0021"));
    assert!(fs::read_to_string(path).unwrap().contains("let a = 1"));
}
#[test]
fn extended_status_lint_is_opt_in_suppressible_and_never_changes_an_api() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join("lookup.finch");
    let src = "func first(_ v: Int, _ ok: Bool) -> (Int, Bool) { (v, ok) }\n";
    fs::write(&path, src).unwrap();
    success(&lint(root, &["-Dwarnings", "lookup.finch"]));
    let out = lint(
        root,
        &["--fix", "--extended", "--deny-warnings", "lookup.finch"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("L0027"));
    assert_eq!(fs::read_to_string(path).unwrap(), src);
    success(&lint(
        root,
        &[
            "--extended",
            "--allow",
            "L0027",
            "-Dwarnings",
            "lookup.finch",
        ],
    ));
}

/// The edit names every type as the file has to write it.
#[test]
fn a_made_collection_names_the_modules_of_its_items() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let manifest = "[package]\nname = \"shop\"\nversion = \"0.1.0\"\n";
    write("finch.toml", manifest);
    write("src/model/model.finch", "pub struct Saved {}\n");
    write(
        "src/lib.finch",
        "import collections
import shop.model
pub func saved() -> [model.Saved] { [] }
pub func queue() -> collections.Deque<model.Saved> { collections.Deque<model.Saved>() }
",
    );
    let program = |value: &str| {
        format!(
            "import collections
import shop.model

func rest(_ list: [(Int, [model.Saved?])]) -> collections.Deque<(Int, [model.Saved?])> {{
    {value}
}}
func main() {{ print(rest([]).count) }}
"
        )
    };
    write("src/main.finch", &program("list"));
    success(&lint(root, &["--fix"]));
    let after = fs::read_to_string(root.join("src/main.finch")).unwrap();
    let value = "Deque<(Int, [model.Saved?])>.from(items: list)";
    assert_eq!(after, program(value));
    success(&lint(root, &["--deny-warnings"]));

    // This file does not import the module of the items, so it has no name
    // for them and gets no edit.
    let source = "import collections
import shop

func main() {
    var kept = shop.queue()
    kept = shop.saved()
    print(kept.count)
}
";
    write("src/main.finch", source);
    let refused = lint(root, &["--fix"]);
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(
        message.contains("write `Deque<Saved>.from(items: ...)`\n"),
        "{message}"
    );
    assert_eq!(
        fs::read_to_string(root.join("src/main.finch")).unwrap(),
        source
    );
}
