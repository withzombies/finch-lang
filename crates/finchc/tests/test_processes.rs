//! Each test case has a process of its own: its limit, its folder, its turn
//! and its end, also when somebody stops the run. The other commands leave no
//! files either when they are stopped.

#![allow(clippy::unwrap_used)]

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tempfile::TempDir;

/// A folder with the program, one for temporary files and one that the program
/// finds in `SHARED`.
struct Project(TempDir);

impl Project {
    fn new(source: &str) -> Self {
        let project = Self(TempDir::new().unwrap());
        for folder in ["tmp", "shared"] {
            fs::create_dir(project.path().join(folder)).unwrap();
        }
        fs::write(project.path().join("a_tests.finch"), source).unwrap();
        project
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn command(&self, options: &[&str]) -> Command {
        let mut command = self.finchc(&["test", "a_tests.finch"]);
        command.args(options);
        command
    }

    fn finchc(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
        command
            .args(arguments)
            .arg("--runtime-lib")
            .arg(common::runtime_lib())
            .current_dir(self.path())
            .env("TMPDIR", self.path().join("tmp"))
            .env("SHARED", self.path().join("shared"));
        command
    }

    /// The output, the errors and the status of a run that leaves nothing.
    fn run(&self, options: &[&str]) -> (String, String, Option<i32>) {
        let limit = Duration::from_secs(240);
        let output = common::run_bounded(&mut self.command(options), limit);
        self.assert_clean();
        (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
            output.status.code(),
        )
    }

    fn assert_clean(&self) {
        let left: Vec<_> = fs::read_dir(self.path().join("tmp"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    fn shared(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.path().join("shared").join(name)).ok()
    }
}

#[test]
fn a_case_ends_at_its_limit_with_its_cleanup() {
    let project = Project::new(
        r#"import fs
import process
import tasks
import time

func note(_ name: String) {
    #require(fs.write(#require(process.envVar("SHARED")) + "/" + name, "cleaned"))
}

@Test(limit: .milliseconds(300))
func sleeps() {
    scoped { tasks.sleep(time.Duration.minutes(10)) } onExit: { #expect("cleanup" == "") }
    print("not reached")
}
@Test(arguments: [1, 2], limit: .milliseconds(300))
func rows(_ n: Int) {
    if n == 2 { withScope { scope in scope.spawn { tasks.sleep(time.Duration.minutes(10)) } } }
}
@Test(limit: .milliseconds(300))
func spins() {
    var n = 0
    while n >= 0 { n = (n + 1) % 1000 }
}
@Test(limit: .milliseconds(300))
func isStuck() { _ = process.shell("trap '' TERM; exec sleep 120") }
@Test(limit: .seconds(90))
func passes() { note("passes") }
"#,
    );
    let started = Instant::now();
    let (out, err, code) = project.run(&[]);
    assert_eq!(code, Some(1), "{out}\n{err}");
    // Whatever does not end by itself is stopped five seconds later.
    assert!(started.elapsed() < Duration::from_secs(60));
    let limit = "\n  the test took longer than its limit of 300 milliseconds\n";
    for name in ["sleeps", "rows[1] 2", "spins", "isStuck"] {
        assert!(out.contains(&format!("test {name} ... FAILED\n")), "{out}");
        assert!(out.contains(&format!("\ntest {name}{limit}")), "{out}");
    }
    assert!(err.contains("    expected \"\"\n"), "{err}");
    assert!(!err.contains("not reached"), "{err}");
    assert!(
        out.ends_with("tests passed:\n2\ntests failed:\n4\n"),
        "{out}"
    );
    assert_eq!(project.shared("passes").as_deref(), Some("cleaned"));
}

#[test]
fn a_case_that_measures_time_runs_after_all_others_and_alone() {
    let project = Project::new(
        r#"import fs
import process
import tasks
import time

func turn(_ name: String) {
    let log = #require(process.envVar("SHARED")) + "/log"
    #require(fs.append(log, f"begin {name}\n"))
    tasks.sleep(time.Duration.milliseconds(150))
    #require(fs.append(log, f"end {name}\n"))
}
@Test(alone: true) func first() { turn("alone1") }
@Test(arguments: [1, 2, 3, 4]) func others(_ n: Int) { turn(f"other{n}") }
@Test(alone: true) func last() { turn("alone2") }
"#,
    );
    let (out, err, code) = project.run(&["--jobs", "4"]);
    assert_eq!(code, Some(0), "{out}\n{err}");
    // The report keeps the order of the source.
    assert!(out.starts_with("test first ... ok\ntest others[0] 1 ... ok\n"));
    let log = project.shared("log").unwrap();
    let lines: Vec<_> = log.lines().collect();
    let (others, alone) = lines.split_at(8);
    assert!(others.iter().all(|line| line.contains("other")), "{log}");
    assert!(others[1].starts_with("begin"), "{log}");
    assert_eq!(
        alone,
        ["begin alone1", "end alone1", "begin alone2", "end alone2"]
    );
}

#[test]
fn cases_that_share_a_name_never_overlap() {
    let project = Project::new(
        r#"import fs
import process
import tasks
import time

func turn(_ name: String, _ n: Int) {
    let shared = #require(process.envVar("SHARED"))
    #require(fs.createDir(f"{shared}/{name}"))
    tasks.sleep(time.Duration.milliseconds(50))
    #require(fs.removeDir(f"{shared}/{name}"))
    #require(fs.append(shared + "/log", f"{name} {n}\n"))
}
@Test func free() { #expect(true) }
@Test(arguments: [1, 2, 3], limit: .seconds(50), sharing: "postgres") func rows(_ n: Int) { turn("postgres", n) }
@Test(sharing: "postgres") func another() { turn("postgres", 4) }
@Test(sharing: "mysql", alone: false) func other() { turn("mysql", 1) }
"#,
    );
    let several = project.run(&["--jobs", "6", "--repeat", "3"]);
    assert_eq!(several.2, Some(0), "{}\n{}", several.0, several.1);
    assert_eq!(project.shared("log").unwrap().lines().count(), 15);
    // The report is the same as that of one job.
    assert_eq!(project.run(&["--jobs", "1", "--repeat", "3"]), several);
}

#[test]
fn a_case_that_ends_its_program_has_failed() {
    let project = Project::new(
        r#"import process
import fs
import tempfile
@Test func leaves() { _ = process.shell("kill -s TERM $PPID"); while true {} }
@Test func ownFolder() {
    let folder = #require(process.envVar("TMPDIR"))
    #expect(#require(fs.readDir(folder)).isEmpty)
    #require(fs.write(folder + "/left", "x"))
    #expect(#require(tempfile.TempDir.create()).path().hasPrefix(folder))
}
@Test func otherFolder() { #expect(#require(fs.readDir(#require(process.envVar("TMPDIR")))).isEmpty) }
"#,
    );
    let (out, err, code) = project.run(&[]);
    assert_eq!(code, Some(1), "{out}\n{err}");
    let reason = "\ntest leaves\n  the test program ended: signal: 15 (SIGTERM)\n";
    assert!(out.contains(reason), "{out}");
    assert!(
        out.ends_with("tests passed:\n2\ntests failed:\n1\n"),
        "{out}\n{err}"
    );
}

/// Start a run with two cases that sleep, each with a process of its own, and
/// wait until both run.
fn running(project: &Project, ignored: Option<&str>) -> (Child, Vec<i32>) {
    let mut command = project.command(&["--jobs", "2"]);
    if let Some(signal) = ignored {
        let mut shell = Command::new("/bin/sh");
        shell
            .args(["-c", &format!("trap '' {signal}; exec \"$@\""), "sh"])
            .arg(command.get_program())
            .args(command.get_args())
            .current_dir(project.path());
        for (name, value) in command.get_envs() {
            shell.env(name, value.unwrap());
        }
        command = shell;
    }
    let mut child = command
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    loop {
        let ids = [project.shared("1"), project.shared("2")];
        let ids: Vec<i32> = ids
            .iter()
            .flatten()
            .flat_map(|text| text.split_whitespace())
            .map(|id| id.parse().unwrap())
            .collect();
        if ids.len() == 4 {
            return (child, ids);
        }
        assert!(child.try_wait().unwrap().is_none(), "it ended too early");
        assert!(started.elapsed() < Duration::from_secs(120));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Each case notes the numbers of its own process and of its child.
const SLEEPERS: &str = r#"import process
@Test(arguments: [1, 2])
func sleeps(_ n: Int) {
    _ = process.shell(f"echo $PPID $$ > $SHARED/part{n}; mv $SHARED/part{n} $SHARED/{n}; exec sleep 100")
}
"#;

#[test]
fn a_signal_to_the_runner_ends_every_process_and_folder() {
    for signal in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        let project = Project::new(SLEEPERS);
        let (mut child, ids) = running(&project, None);
        let runner = Pid::from_raw(i32::try_from(child.id()).unwrap());
        kill(runner, signal).unwrap();
        // The status tells a shell that a signal ended it.
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(signal as i32), "{status}");
        project.assert_clean();
        let started = Instant::now();
        for id in ids {
            while kill(Pid::from_raw(id), None).is_ok() {
                assert!(started.elapsed() < Duration::from_secs(20), "{id} is left");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// Run `command` until the program or linker under it writes its number into
/// `shared/id`, then end it with `signal`. Returns that number.
fn stop(project: &Project, command: &mut Command, signal: Signal) -> Pid {
    let mut child = command
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let id = loop {
        if let Some(id) = project.shared("id").and_then(|id| id.trim().parse().ok()) {
            break id;
        }
        assert!(child.try_wait().unwrap().is_none(), "it ended too early");
        assert!(started.elapsed() < Duration::from_secs(120));
        std::thread::sleep(Duration::from_millis(20));
    };
    kill(Pid::from_raw(child.id().try_into().unwrap()), signal).unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(signal as i32), "{status}");
    project.assert_clean();
    Pid::from_raw(id)
}

const SLEEPER: &str = r#"import process
func main() { _ = process.shell("echo $PPID > $SHARED/part; mv $SHARED/part $SHARED/id; exec sleep 100") }
"#;

#[test]
fn a_doctest_that_is_stopped_leaves_no_program() {
    for signal in [Signal::SIGINT, Signal::SIGTERM] {
        let project = Project::new("");
        let chapter = format!("```finch\n{SLEEPER}```\n\n```finch\nfunc main() {{}}\n```\n");
        fs::write(project.path().join("chapter.md"), chapter).unwrap();
        let mut doctest = project.finchc(&["doctest", "chapter.md", "--run"]);
        let program = stop(&project, &mut doctest, signal);
        let started = Instant::now();
        while kill(program, None).is_ok() {
            assert!(started.elapsed() < Duration::from_secs(20), "it still runs");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn a_program_or_build_that_is_stopped_leaves_no_file() {
    for signal in [Signal::SIGINT, Signal::SIGTERM] {
        let project = Project::new("");
        fs::write(project.path().join("a.finch"), SLEEPER).unwrap();
        let mut run = project.finchc(&["run", "a.finch"]);
        // As before, the signal ends only `finchc`. A terminal reaches both.
        let program = stop(&project, &mut run, signal);
        kill(program, Signal::SIGKILL).unwrap();

        let project = Project::new("");
        fs::write(project.path().join("a.finch"), SLEEPER).unwrap();
        fs::write(project.path().join("bird"), "the program of before").unwrap();
        let linker = project.path().join("cc");
        let script =
            "#!/bin/sh\necho $$ > $SHARED/part; mv $SHARED/part $SHARED/id; exec sleep 100\n";
        fs::write(&linker, script).unwrap();
        fs::set_permissions(&linker, fs::Permissions::from_mode(0o755)).unwrap();
        let mut build = project.finchc(&["build", "a.finch", "-o", "bird"]);
        let linker = stop(&project, build.env("CC", &linker), signal);
        kill(linker, Signal::SIGKILL).unwrap();
        let mut left: Vec<_> = fs::read_dir(project.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let expected = ["a.finch", "a_tests.finch", "bird", "cc", "shared", "tmp"];
        assert_eq!(left, expected);
        let program = fs::read_to_string(project.path().join("bird")).unwrap();
        assert_eq!(program, "the program of before");
    }
}

#[test]
fn a_signal_that_the_runner_has_to_ignore_changes_nothing() {
    let project = Project::new(SLEEPERS);
    let (mut child, _) = running(&project, Some("HUP"));
    let runner = Pid::from_raw(i32::try_from(child.id()).unwrap());
    kill(runner, Signal::SIGHUP).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(child.try_wait().unwrap().is_none());
    kill(runner, Signal::SIGTERM).unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(15));
    project.assert_clean();
}

#[test]
fn options_that_the_runner_cannot_read_are_refused_at_their_place() {
    for (options, column, text) in [
        (
            "(limit: 5)",
            14,
            "a limit is between 1 millisecond and 24 hours",
        ),
        ("(limit: .seconds(0))", 14, "a limit is between"),
        ("(limit: .hours(25))", 14, "a limit is between"),
        ("(limit: .days(1))", 14, "a limit is between"),
        (
            "(limit: .seconds(half))",
            14,
            "write a number, as in `.seconds(90)`",
        ),
        (
            "(memory: 64)",
            15,
            "a limit of memory is between 1 byte and 1024 GiB",
        ),
        ("(memory: .mib(0))", 15, "a limit of memory is between"),
        ("(memory: .mib(-1))", 15, "a limit of memory is between"),
        ("(memory: .gib(1025))", 15, "a limit of memory is between"),
        ("(memory: .mb(64))", 15, "write a number, as in `.mib(64)`"),
        (
            "(memory: .mib(half))",
            15,
            "write a number, as in `.mib(64)`",
        ),
        (
            "(memory: .mib(1), memory: .mib(2))",
            24,
            "`memory` is given twice",
        ),
        ("(alone: 1)", 14, "`alone` is `true` or `false`"),
        ("(alone: true, alone: true)", 20, "`alone` is given twice"),
        (
            "(slow: true)",
            7,
            "expected `arguments:`, `limit:`, `memory:`, `sharing:`, `alone:` or `tries:`",
        ),
        (
            "(sharing: \"\")",
            16,
            "`sharing` is a text that is not empty",
        ),
        ("(sharing: 1)", 16, "name what the cases share"),
        ("(sharing: f\"{1}\")", 16, "`sharing` is a text"),
        (
            "(sharing: \"db\", alone: true)",
            7,
            "keep `alone: true` if the case measures real time, and otherwise keep `sharing:`",
        ),
        ("(arguments: [])", 18, "a nonempty array literal or a range"),
        ("(arguments: 1...1001)", 18, "of 1 to 1000 numbers"),
        ("(arguments: 3..<3)", 18, "of 1 to 1000 numbers"),
        (
            "(arguments: 1...last)",
            18,
            "a nonempty array literal or a range",
        ),
        ("(tries: 0)", 14, "`tries` is a number of at least 1"),
    ] {
        let project = Project::new(&format!("@Test{options} func a() {{}}\n"));
        let (out, err, code) = project.run(&[]);
        assert_eq!(code, Some(1), "{out}\n{err}");
        for part in ["E0122", text, &format!("a_tests.finch:1:{column}")] {
            assert!(err.contains(part), "{options}: {part}\n{err}");
        }
    }
    let project = Project::new("@Test(alone: true) import fs\n");
    let (_, err, _) = project.run(&[]);
    assert!(err.contains("only a test function has options"), "{err}");
}
