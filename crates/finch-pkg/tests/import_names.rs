//! Modules with the same last name in one package: which one a call reaches.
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

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn a_call_reaches_the_module_that_its_folder_imports() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write(
        root,
        "finch.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    );
    for name in ["shop", "admin"] {
        write(
            root,
            &format!("src/{name}/pages/pages.finch"),
            &format!("pub func title() -> String {{ \"{name} title\" }}\n"),
        );
    }
    let staff = "import app.admin.pages\npub func title() -> String { pages.title() }\n";
    write(root, "src/staff/staff.finch", staff);
    write(
        root,
        "src/main.finch",
        "import app.shop.pages\nimport app.staff\nfunc main() {\n    print(pages.title())\n    print(staff.title())\n}\n",
    );
    let (ok, text) = finch(root, &["run"]);
    assert!(ok, "{text}");
    assert!(text.contains("shop title\nadmin title\n"), "{text}");

    // Every tool refuses the same import in a second file of the folder.
    write(
        root,
        "src/report.finch",
        "import app.admin.pages\nfunc report() -> String { pages.title() }\n",
    );
    for command in ["check", "run", "test", "lint"] {
        let (ok, text) = finch(root, &[command]);
        assert!(!ok, "{command}: {text}");
        assert!(text.contains("error[E0283]"), "{command}: {text}");
        assert!(text.contains("report.finch:1:1"), "{command}: {text}");
        assert!(text.contains("main.finch:1:1"), "{command}: {text}");
    }
}
