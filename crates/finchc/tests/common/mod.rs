//! Shared support for integration tests that build native Finch programs.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tempfile::TempDir;

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// The compiler does not link the runtime. Its own Cargo build can succeed
/// while a stale static archive still exists beside it. Ask Cargo to check
/// freshness once per integration-test executable, including custom targets.
pub fn runtime_lib() -> &'static Path {
    static RT: OnceLock<PathBuf> = OnceLock::new();
    RT.get_or_init(|| {
        let profile = Path::new(env!("CARGO_BIN_EXE_finchc"))
            .parent()
            .expect("target profile");
        let mut target_dir = profile.parent().expect("Cargo target directory");
        let mut build = Command::new(env!("CARGO"));
        build.args(["build", "--locked", "-p", "finch-rt"]);
        if let Some(triple) = target_dir.file_name().and_then(|s| s.to_str())
            && (triple.ends_with("-apple-darwin") || triple.contains("-unknown-linux-"))
        {
            build.args(["--target", triple]);
            target_dir = target_dir.parent().expect("target directory above triple");
        }
        if !profile.ends_with("debug") {
            build
                .arg("--profile")
                .arg(profile.file_name().expect("profile name"));
        }
        let output = build
            .arg("--target-dir")
            .arg(target_dir)
            .current_dir(workspace_root())
            .output()
            .expect("build Finch runtime");
        let path = profile.join("libfinch_rt.a");
        assert!(
            output.status.success() && path.is_file(),
            "cannot build {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        path
    })
}

/// Parse the two-line native test runner summary.
pub fn passed_count(stdout: &str) -> Option<usize> {
    let mut lines = stdout.lines().map(str::trim);
    lines.find(|line| *line == "tests passed:")?;
    lines.next()?.parse().ok()
}

/// Keep the last messages from a timed-out program, even with a large log.
fn capture_tail(file: &mut fs::File) -> String {
    let end = file.seek(SeekFrom::End(0)).expect("size of capture");
    let start = end.saturating_sub(4096);
    file.seek(SeekFrom::Start(start)).expect("seek capture");
    let mut bytes = Vec::new();
    file.take(end - start)
        .read_to_end(&mut bytes)
        .expect("read tail");
    String::from_utf8_lossy(&bytes).into_owned()
}

/// How long a test program may run before the test stops it and fails.
///
/// Such a program takes about a second on an idle machine. On a busy one the
/// system can keep it from the processor for much longer. We saw correct runs
/// that had used less than a second of CPU time after 20 seconds. A program
/// that hangs still fails, only later.
pub const PROGRAM_LIMIT: Duration = Duration::from_secs(120);

/// Capture both streams in files so a verbose child cannot stall on a full
/// pipe while the test waits for it to exit. A timeout stops the command's
/// own process group, including the application started by `finchc run`.
pub fn run_bounded(command: &mut Command, timeout: Duration) -> Output {
    try_run_bounded(command, timeout).unwrap_or_else(|message| panic!("{message}"))
}

pub fn try_run_bounded(command: &mut Command, timeout: Duration) -> Result<Output, String> {
    let mut stdout = tempfile::tempfile().expect("capture stdout");
    let mut stderr = tempfile::tempfile().expect("capture stderr");
    let mut child = command
        .process_group(0)
        .stdout(stdout.try_clone().expect("stdout handle"))
        .stderr(stderr.try_clone().expect("stderr handle"))
        .spawn()
        .unwrap_or_else(|err| panic!("starting {command:?}: {err}"));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            break status;
        }
        if Instant::now() >= deadline {
            // The unreaped child still owns its PID, which is also the ID
            // of the group we created at spawn. Signal it before waiting.
            let group = Pid::from_raw(child.id().try_into().expect("Unix child PID"));
            let killed = killpg(group, Signal::SIGKILL);
            if killed.is_err() {
                let _ = child.kill();
            }
            let waited = child.wait();
            return Err(format!(
                "{command:?} timed out after {timeout:?}\n\
                 kill group {group}: {killed:?}, wait: {waited:?}\n\
                 stdout tail: {}\nstderr tail: {}",
                capture_tail(&mut stdout),
                capture_tail(&mut stderr)
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let read = |file: &mut fs::File| {
        file.rewind().expect("rewind capture");
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).expect("read capture");
        bytes
    };
    Ok(Output {
        status,
        stdout: read(&mut stdout),
        stderr: read(&mut stderr),
    })
}

/// Return the temporary directory alongside the binary to keep it alive.
pub fn build_finch_profile(name: &str, source: &str, release: bool) -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("create build directory");
    let input = dir.path().join(format!("{name}.finch"));
    let binary = dir.path().join(name);
    fs::write(&input, source).expect("write source");
    let build = run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("build")
            .arg(&input)
            .arg("-o")
            .arg(&binary)
            .arg("--runtime-lib")
            .arg(runtime_lib())
            .args(release.then_some("--release"))
            .current_dir(workspace_root()),
        Duration::from_secs(120),
    );
    assert!(
        build.status.success(),
        "finchc build {name} (release={release}): {build:?}"
    );
    (dir, binary)
}

/// Cap the memory a regression can touch. The stack limit is 1 GiB
/// and a complete run peaks well below this.
pub const MEMORY_KIB: u64 = 6 * 1024 * 1024;

/// Kill a program that keeps growing, long before it hurts the machine.
#[allow(clippy::expect_used)]
pub fn run_watched(binary: &Path, args: &[&str]) -> (Output, u64) {
    let child = Command::new(binary)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start program");
    let pid = child.id().to_string();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let start = std::time::Instant::now();
            let mut peak = 0;
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                let out = Command::new("ps")
                    .args(["-o", "rss=", "-p", &pid])
                    .output()
                    .expect("read memory use");
                let now = String::from_utf8_lossy(&out.stdout);
                peak = peak.max(now.trim().parse().unwrap_or(0));
                if peak > MEMORY_KIB || start.elapsed() > Duration::from_secs(60) {
                    let _ = Command::new("kill").args(["-9", &pid]).status();
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            peak
        });
        let output = child.wait_with_output().expect("wait for program");
        done.store(true, std::sync::atomic::Ordering::Release);
        (output, watcher.join().expect("watch memory"))
    })
}

/// Run the program in both profiles.
pub fn check_both(name: &str, source: &str, expected: &str) {
    for release in [false, true] {
        let (_directory, binary) = build_finch_profile(name, source, release);
        let out = run_bounded(&mut Command::new(binary), PROGRAM_LIMIT);
        let error = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "{name} release={release}: {error}"
        );
        assert!(out.status.success() && error.is_empty(), "{name}: {error}");
    }
}

/// Also run it in the interpreter, with every value counted and without.
pub fn check_all(name: &str, source: &str, expected: &str) {
    check_both(name, source, expected);
    let folder = tempfile::tempdir().expect("folder");
    let input = folder.path().join("program.finch");
    std::fs::write(&input, source).expect("write source");
    let out = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args(["interpret", "--compare"])
        .arg(&input)
        .output()
        .expect("run the interpreter");
    assert!(
        out.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "{name}");
}

/// Put each indented line of generated code behind the line before it, because
/// a file has at most 1,500 lines. The code must not hold a comment or a text
/// of several lines.
pub fn folded(code: &str) -> String {
    let mut out = String::new();
    for line in code.lines().filter(|line| !line.trim().is_empty()) {
        let text = line.trim();
        let inside = line.starts_with([' ', '}']) && !out.is_empty();
        if !inside {
            out.push('\n');
        } else if text.starts_with('}') || out.ends_with('{') || out.ends_with(" in") {
            out.push(' ');
        } else {
            out.push_str("; ");
        }
        out.push_str(text);
    }
    out.push('\n');
    out
}
