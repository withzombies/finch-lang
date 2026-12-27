//! `finch test` uses a finished test program again, and only if nothing in it changed.
//! What it says on standard error tells which suites it built.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

struct Ran {
    ok: bool,
    out: String,
    err: String,
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_finch"));
    command.args(args).current_dir(dir);
    command
}

fn finch(dir: &Path, args: &[&str]) -> Ran {
    ran(command(dir, args).output().expect("run finch"))
}

fn ran(out: std::process::Output) -> Ran {
    Ran {
        ok: out.status.success(),
        out: String::from_utf8(out.stdout).unwrap(),
        err: String::from_utf8(out.stderr).unwrap(),
    }
}

impl Ran {
    /// The suites after `word`, such as `Compiling`, in their order.
    fn suites(&self, word: &str) -> Vec<&str> {
        let lines = self.err.lines().map(str::trim);
        let named = lines.filter_map(|line| line.strip_prefix(word)?.strip_prefix(" app ("));
        named.filter_map(|name| name.strip_suffix(')')).collect()
    }

    /// How many failed cases printed the line `text`.
    fn printed(&self, text: &str) -> usize {
        self.err.lines().filter(|line| *line == text).count()
    }

    #[track_caller]
    fn passes(self) -> Self {
        assert!(self.ok, "{}{}", self.out, self.err);
        self
    }
}

fn write(root: &Path, path: &str, text: impl AsRef<[u8]>) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

const MANIFEST: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[files]\npages = \"public\"\n\n[dev-dependencies]\nkit = { path = \"../kit\" }\n";
const LIBRARY: &str = "import app.pages
import fs

pub func title() -> Result<String, fs.FsError> { pages.root().readString(\"title.txt\") }

pub func visits() -> Int { 1 }

@Test
func countsVisits() { #expect(visits() > 0) }
";
const VISITS: &str = "import app
import support

@Test
func startsWithOne() { support.checkVisits(app.visits()) }
";
const TITLES: &str = "import app
import fs

@Test
func hasATitle() -> Result<Void, fs.FsError> {
    #expect((app.title()?).count > 2)
    return .ok(())
}
";
/// The checker warns about the text of the command.
const WARNS: &str = "import process

func list(_ name: String) { _ = process.shell(f\"ls {name}\") }

@Test
func buildsACommand() { #expect(true) }
";
const LIB: &str = "unittests src/lib.finch";
const ALL: [&str; 3] = [LIB, "tests/titles.finch", "tests/visits.finch"];

/// A package `app` that uses all kinds of input, beside its dependency `kit`.
fn project() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write(
        root,
        "kit/finch.toml",
        "[package]\nname = \"kit\"\nversion = \"0.1.0\"\n",
    );
    write(root, "kit/src/lib.finch", "pub func least() -> Int { 1 }\n");
    write(root, "app/finch.toml", MANIFEST);
    write(root, "app/public/title.txt", "Wrens");
    write(root, "app/src/lib.finch", LIBRARY);
    write(
        root,
        "app/src/more_tests.finch",
        "@Test\nfunc countsAgain() { #expect(visits() < 9) }\n",
    );
    write(
        root,
        "app/tests/support/checks.finch",
        "import kit\n\npub func checkVisits(_ n: Int) { #expect(n >= kit.least()) }\n",
    );
    write(root, "app/tests/visits.finch", VISITS);
    write(root, "app/tests/titles.finch", TITLES);
    let app = root.join("app");
    (tmp, app)
}

/// A package with nothing but these files in `tests/`.
fn suites(files: &[(&str, &str)]) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";
    write(tmp.path(), "finch.toml", manifest);
    write(tmp.path(), "src/lib.finch", "pub func one() -> Int { 1 }\n");
    for (name, text) in files {
        write(tmp.path(), &format!("tests/{name}.finch"), text);
    }
    tmp
}

#[test]
fn a_second_run_builds_nothing_and_reports_the_same() {
    let (_tmp, app) = project();
    let first = finch(&app, &["test"]).passes();
    assert_eq!(first.suites("Compiling"), ALL);
    assert_eq!(first.out.matches(" ... ok").count(), 4, "{}", first.out);

    let second = finch(&app, &["test"]).passes();
    assert_eq!(second.err, "", "a silent hit");
    assert_eq!(second.out, first.out);
    let told = finch(&app, &["test", "-v"]).passes();
    assert_eq!(told.suites("Fresh"), ALL);
    assert_eq!(told.out, first.out);
    // The names under which the programs ran are gone.
    let deps = fs::read_dir(app.join("target/debug/deps")).unwrap();
    let names = deps.map(|entry| entry.unwrap().file_name().into_string().unwrap());
    let left: Vec<_> = names.filter(|name| name.starts_with('.')).collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn every_input_builds_the_suites_that_have_it() {
    let (tmp, app) = project();
    let root = tmp.path();
    finch(&app, &["test"]).passes();
    let titles = &ALL[1..2];
    let visits = &ALL[2..];
    for (file, text, compiled) in [
        (
            "app/tests/visits.finch",
            format!("{VISITS}// more\n"),
            visits,
        ),
        (
            "app/tests/support/checks.finch",
            "pub func checkVisits(_ n: Int) { #expect(n > 0) }\n".to_owned(),
            &ALL[1..],
        ),
        ("app/src/lib.finch", format!("{LIBRARY}// more\n"), &ALL),
        (
            "app/src/more_tests.finch",
            "@Test\nfunc countsOnceMore() { #expect(visits() < 8) }\n".to_owned(),
            &ALL[..1],
        ),
        (
            "kit/src/lib.finch",
            "pub func least() -> Int { 0 }\n".to_owned(),
            &ALL,
        ),
        ("app/finch.toml", format!("{MANIFEST}# more\n"), &ALL),
        (
            "app/tests/titles.finch",
            TITLES.replace("> 2", "> 3"),
            titles,
        ),
    ] {
        write(root, file, text);
        let changed = finch(&app, &["test"]).passes();
        assert_eq!(changed.suites("Compiling"), compiled, "{file}");
        assert_eq!(finch(&app, &["test"]).passes().err, "", "{file}");
    }

    // The packed files are data, so the object of the program stays right. Its
    // own suite has no test that reads them.
    write(root, "app/public/title.txt", "A");
    let packed = finch(&app, &["test"]);
    assert!(!packed.ok, "the new title is too short: {}", packed.out);
    assert_eq!(packed.suites("Compiling"), [""; 0], "{}", packed.err);
    assert!(
        packed.suites("Linking").contains(&titles[0]),
        "{}",
        packed.err
    );
    write(root, "app/public/title.txt", "Robins");
    finch(&app, &["test"]).passes();

    let release = finch(&app, &["test", "--release"]).passes();
    assert_eq!(release.suites("Compiling"), ALL);
    assert_eq!(finch(&app, &["test", "--release"]).passes().err, "");
    assert_eq!(finch(&app, &["test"]).passes().err, "");
}

#[test]
fn the_names_of_tests_have_a_program_of_their_own() {
    let (_tmp, app) = project();
    let one = finch(&app, &["test", "startsWith"]).passes();
    assert_eq!(one.suites("Compiling"), ALL);
    assert_eq!(one.out.matches(" ... ok").count(), 1, "{}", one.out);
    assert_eq!(one.out.matches("running 0 tests").count(), 2, "{}", one.out);
    let again = finch(&app, &["test", "startsWith"]).passes();
    assert_eq!((again.err.as_str(), &again.out), ("", &one.out));

    let other = finch(&app, &["test", "hasA"]).passes();
    assert_eq!(other.suites("Compiling"), ALL);
    assert!(other.out.contains("test hasATitle ... ok"), "{}", other.out);
    assert!(!other.out.contains("startsWithOne"), "{}", other.out);
    // The programs with all tests stay when an edit is undone.
    finch(&app, &["test"]).passes();
    write(&app, "tests/visits.finch", format!("{VISITS}// more\n"));
    let edited = finch(&app, &["test", "startsWith"]).passes();
    assert_eq!(
        edited.suites("Compiling"),
        ALL[2..],
        "the others are complete"
    );
    write(&app, "tests/visits.finch", VISITS);
    assert_eq!(finch(&app, &["test"]).passes().err, "");

    // A name hides no error, also when the suite was right before.
    write(
        &app,
        "tests/visits.finch",
        format!("{VISITS}func wrong() -> Int {{ \"\" }}\n"),
    );
    for _ in 0..2 {
        let wrong = finch(&app, &["test", "hasA"]);
        assert!(!wrong.ok && wrong.out.is_empty(), "{}", wrong.out);
        assert!(wrong.err.contains("visits.finch:6:"), "{}", wrong.err);
    }
}

#[test]
fn a_new_runtime_only_links() {
    let tmp = suites(&[]);
    let root = tmp.path();
    let runtime = finchc::locate_runtime_lib(&finchc::RuntimeSearchConfig {
        allow_cargo_build: true,
        ..Default::default()
    })
    .expect("locate runtime");
    write(
        root,
        "tests/ones.finch",
        "import app\n\n@Test\nfunc isOne() { #expect(app.one() == 1) }\n",
    );
    fs::copy(&runtime, root.join("runtime.a")).unwrap();
    let args = ["test", "--runtime-lib", "runtime.a"];
    finch(root, &args).passes();
    assert_eq!(finch(root, &args).passes().err, "");
    fs::copy(&runtime, root.join("new.a")).unwrap();
    fs::rename(root.join("new.a"), root.join("runtime.a")).unwrap();
    let linked = finch(root, &args).passes();
    // The library has no tests, so it has no program either.
    assert_eq!(linked.suites("Linking"), ["tests/ones.finch"]);
    assert_eq!(linked.suites("Compiling"), [""; 0]);
    assert_eq!(finch(root, &args).passes().err, "");
}

/// The report must be that of a program with only these cases.
fn a_name_starts_only_its_cases(files: &[(&str, &str)], name: &str) {
    let tmp = suites(files);
    let root = tmp.path();
    let selected = finch(root, &["test", name]);
    assert!(!selected.suites("Compiling").is_empty());
    finch(root, &["test"]);
    let complete = finch(root, &["test", "-v", name]);
    let fresh = complete.suites("Fresh").len();
    assert_eq!(fresh, files.len() + 1, "{}", complete.err);
    let quiet = finch(root, &["test", name]);
    let is_result = |line: &&str| !line.starts_with("   Compiling");
    let results: Vec<_> = selected.err.lines().filter(is_result).collect();
    assert_eq!(quiet.err.lines().collect::<Vec<_>>(), results);
    assert_eq!((quiet.ok, quiet.out), (selected.ok, selected.out));
    // Several commands can look at one program, and none of them compiles.
    let start = |_| {
        let mut command = command(root, &["test", name]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command.spawn().unwrap()
    };
    for child in [0; 4].map(start) {
        let ran = ran(child.wait_with_output().unwrap());
        assert_eq!(ran.suites("Compiling"), [""; 0], "{}", ran.err);
    }
}

#[test]
fn a_name_gives_the_same_report_from_the_complete_program() {
    // The chosen cases are neither the first ones nor side by side, and one runs alone.
    let birds = "@Test
func first() { #expect(false) }

@Test(arguments: [3, 4, 5])
func bird(_ n: Int) {
    print(f\"n is {n}\")
    #expect(n == 4)
}

@Test
func between() { #expect(false) }

@Test(alone: true)
func birdAlone() {
    print([\"a\": 1, \"b\": 2, \"c\": 3, \"d\": 4].keys().join(\"\"))
    #expect(false)
}

@Test
func birdLast() { #expect(1 == 2) }
";
    let files = [("birds", birds), ("warns", WARNS)];
    a_name_starts_only_its_cases(&files, "bird");
    a_name_starts_only_its_cases(&files, "bird[2]");
    a_name_starts_only_its_cases(&files, "birdLast");
    a_name_starts_only_its_cases(&files, "noSuchTest");
}

fn says(value: &str) -> String {
    format!("@Test\nfunc speaks() {{\n    print(\"{value}\")\n    #expect(false)\n}}\n")
}

#[test]
fn a_damaged_or_stopped_build_is_built_again() {
    let tmp = suites(&[("speech", &says("wren"))]);
    let root = tmp.path();
    let speaks = |word: &str, value: &str| {
        let ran = finch(root, &["test", "--test", "speech"]);
        assert!(ran.printed(value) > 0, "{value}: {}{}", ran.out, ran.err);
        assert!(ran.out.contains("test speaks ... FAILED"), "{}", ran.out);
        let said: Vec<_> = ran
            .err
            .lines()
            .filter(|line| line.contains("app ("))
            .collect();
        let expected = format!("{word} app (tests/speech.finch)");
        match word {
            "" => assert!(said.is_empty(), "{said:?}"),
            _ => assert!(said.len() == 1 && said[0].trim() == expected, "{said:?}"),
        }
    };
    speaks("Compiling", "wren");
    speaks("", "wren");

    let program = root.join("target/debug/deps/app_itest_speech");
    let record = root.join("target/debug/deps/app_itest_speech.program.json");
    let object = root.join("target/debug/deps/app_itest_speech.finch.o");
    let whole = fs::read(&record).unwrap();
    let text = String::from_utf8(whole.clone()).unwrap();
    for damaged in [
        &whole[..whole.len() / 2],
        b"",
        b"\xff\x00",
        text.replace("speaks", "barks").as_bytes(),
    ] {
        fs::write(&record, damaged).unwrap();
        speaks("Compiling", "wren");
        speaks("", "wren");
    }
    // Linux refuses to write into a program for a moment after it ran.
    fs::remove_file(&program).unwrap();
    fs::write(&program, "no program").unwrap();
    speaks("Linking", "wren");
    fs::remove_file(&program).unwrap();
    speaks("Linking", "wren");
    fs::remove_file(&program).unwrap();
    fs::write(&object, "no object").unwrap();
    speaks("Compiling", "wren");

    // Stop between the compiler and the finished program. Neither the old nor
    // the new sources may then get the program of the other ones.
    let stop = || {
        let mut stopped = command(root, &["test", "--test", "speech"]);
        let stopped = ran(stopped.env("CC", "false").output().unwrap());
        assert!(!stopped.ok && stopped.out.is_empty(), "{}", stopped.out);
    };
    write(root, "tests/speech.finch", says("robin"));
    stop();
    speaks("Linking", "robin");
    write(root, "tests/speech.finch", says("wren"));
    stop();
    write(root, "tests/speech.finch", says("robin"));
    speaks("Compiling", "robin");
}

#[test]
fn a_warning_appears_on_each_run() {
    let tmp = suites(&[("warns", WARNS)]);
    let root = tmp.path();
    let first = finch(root, &["test"]).passes();
    assert_eq!(
        first.err.matches("warning[W0001]").count(),
        1,
        "{}",
        first.err
    );
    let is_ours = |line: &&str| !line.contains("Compiling");
    let warning: Vec<_> = first.err.lines().filter(is_ours).collect();
    for args in [&["test"][..], &["test", "--test", "warns"]] {
        let again = finch(root, args).passes();
        assert_eq!(again.err.lines().collect::<Vec<_>>(), warning);
    }
    // Also with a name, for which no test may be left.
    for _ in 0..2 {
        let none = finch(root, &["test", "noSuchTest"]).passes();
        assert!(none.err.contains("warning[W0001]"), "{}", none.err);
    }
}

#[test]
fn the_output_is_the_same_for_one_and_many_builds() {
    let wrong = "func wrong() -> Int { \"\" }\n";
    let slow = format!(
        "{WARNS}{}",
        "func more() -> Int { 1 }\n".replace("more", "fill")
    );
    let filler: String = (0..400)
        .map(|n| format!("func f{n}(_ a: Int) -> Int {{ a + {n} }}\n"))
        .collect();
    // The first suite takes longest, so the others end before it.
    let slow = format!("{slow}{filler}");
    let tmp = suites(&[
        ("a", &slow),
        ("b", WARNS),
        ("c", WARNS),
        ("d", WARNS),
        ("e", WARNS),
    ]);
    let root = tmp.path();
    let cold = |jobs: &str| {
        let _ = fs::remove_dir_all(root.join("target"));
        finch(root, &["test", "--jobs", jobs])
    };
    let one = cold("1").passes();
    let names = ["a", "b", "c", "d", "e"].map(|name| format!("tests/{name}.finch"));
    assert_eq!(one.suites("Compiling")[1..], names);
    assert_eq!(one.err.matches("warning[W0001]").count(), 5, "{}", one.err);
    let many = cold("8").passes();
    assert_eq!((many.err, many.out), (one.err, one.out));

    // The first error in the order counts, not the one that is found first.
    write(root, "tests/a.finch", format!("{slow}{wrong}"));
    write(root, "tests/c.finch", wrong);
    let one = cold("1");
    let many = cold("8");
    assert!(!one.ok && !many.ok);
    assert!(
        one.err.contains("a.finch:") && !one.err.contains("c.finch:"),
        "{}",
        one.err
    );
    assert_eq!((many.err, many.out), (one.err, one.out));
}

#[test]
fn two_commands_at_once_get_their_own_programs() {
    let tests: String = ["wren", "robin", "finch"]
        .iter()
        .map(|bird| says(bird).replace("speaks", bird))
        .collect();
    let tmp = suites(&[("birds", &tests), ("more", &tests)]);
    let root = tmp.path();
    write(root, "src/main.finch", "func main() { print(1) }\n");
    for _ in 0..3 {
        let start = |args: &[&str]| {
            let mut command = command(root, args);
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            command.spawn().unwrap()
        };
        let named = ["wren", "robin", "finch"].map(|bird| (bird, start(&["test", bird])));
        let same = [(); 2].map(|()| start(&["test"]));
        let builds = [(); 2].map(|()| start(&["build"]));
        for (bird, child) in named {
            let ran = ran(child.wait_with_output().unwrap());
            assert_eq!(
                ran.out.matches(" ... FAILED").count(),
                2,
                "{}{}",
                ran.out,
                ran.err
            );
            assert_eq!(
                ran.out
                    .matches(&format!("test {bird} ... FAILED\n"))
                    .count(),
                2
            );
            assert_eq!(ran.printed(bird), 2, "{}", ran.err);
        }
        for child in same {
            let ran = ran(child.wait_with_output().unwrap());
            assert_eq!(
                ran.out.matches(" ... FAILED").count(),
                6,
                "{}{}",
                ran.out,
                ran.err
            );
        }
        for child in builds {
            ran(child.wait_with_output().unwrap()).passes();
        }
        write(root, "src/lib.finch", "pub func one() -> Int { 2 }\n");
    }
}

#[test]
fn a_run_keeps_its_program_when_another_command_builds_the_suite_again() {
    let waits = |value: &str| {
        format!(
            "import fs
import tasks
import time

@Test
func a_waits() {{
    _ = fs.write(\"started\", \"\")
    while !fs.exists(\"go\") {{ tasks.sleep(time.Duration.milliseconds(5)) }}
}}

{}",
            says(value).replace("speaks", "b_speaks")
        )
    };
    let tmp = suites(&[("speech", &waits("wren"))]);
    let root = tmp.path();
    let args = ["test", "--jobs", "1", "--test", "speech"];
    let mut first = command(root, &args);
    let first = first.stdout(Stdio::piped()).stderr(Stdio::piped());
    let first = first.spawn().unwrap();
    let end = Instant::now() + Duration::from_secs(120);
    while !root.join("started").exists() {
        assert!(Instant::now() < end, "the first case never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    write(root, "tests/speech.finch", says("robin"));
    let second = finch(root, &args);
    write(root, "go", "");
    let first = ran(first.wait_with_output().unwrap());
    assert!(second.printed("robin") > 0, "{}{}", second.out, second.err);
    assert!(
        first.out.contains("test b_speaks ... FAILED"),
        "{}",
        first.out
    );
    assert!(first.printed("wren") == 1, "{}{}", first.out, first.err);
    assert_eq!(first.printed("robin"), 0, "{}", first.err);
}
