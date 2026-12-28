//! What the tests of `finch test` and `finch mutate` share.

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

pub struct Ran {
    pub code: Option<i32>,
    pub out: String,
    pub err: String,
}

/// Run `finch` with one of its commands.
pub fn finch(dir: &Path, command: &str, args: &[&str]) -> Ran {
    let mut finch = Command::new(env!("CARGO_BIN_EXE_finch"));
    let out = finch.arg(command).args(args).current_dir(dir).output();
    let out = out.expect("run finch");
    Ran {
        code: out.status.code(),
        out: String::from_utf8(out.stdout).unwrap(),
        err: String::from_utf8(out.stderr).unwrap(),
    }
}

/// What `finch test` prints after the results of the tests.
#[allow(dead_code)]
pub fn after_tests(ran: &Ran) -> &str {
    let last = ran.out.rfind("test result:");
    let last = last.unwrap_or_else(|| panic!("{}{}", ran.out, ran.err));
    ran.out[last..].split_once("\n\n").unwrap().1
}

/// Write files below `folder`.
pub fn write(folder: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = folder.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

pub const MANIFEST: (&str, &str) = (
    "finch.toml",
    "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
);

pub fn package(files: &[(&str, &str)]) -> TempDir {
    let folder = TempDir::new().unwrap();
    write(folder.path(), files);
    write(folder.path(), &[MANIFEST]);
    folder
}

/// Two test files that fail if they ever run at once. `finch test` runs one file
/// after the other, so tests of two files need no common name for something that
/// both use.
#[allow(dead_code)]
pub fn files_that_must_not_meet() -> TempDir {
    let source = "pub func isLow(_ n: Int) -> Bool { n < 9 && n != 5 }\n";
    let app = package(&[("src/lib.finch", source)]);
    let place = app.path().join("in_use");
    let place = place.display();
    for (file, number) in [("first", 1), ("second", 2)] {
        let test = format!(
            "import app
import fs
import tasks
import time

@Test(sharing: \"{file}\")
func {file}() {{
    #require(fs.createDir(\"{place}\"))
    tasks.sleep(time.Duration.milliseconds(50))
    #require(fs.removeDir(\"{place}\"))
    #expect(app.isLow({number}))
}}
"
        );
        write(app.path(), &[(&format!("tests/{file}.finch"), &test)]);
    }
    app
}
