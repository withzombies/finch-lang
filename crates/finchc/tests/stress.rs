//! Compile standalone stress cases for both Finch optimization levels.
//! All cases self-check using precondition and emit a deterministic summary.

#![allow(clippy::expect_used, clippy::panic)]

use std::fmt::Write;
use std::fs;
use std::num::NonZeroUsize;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub mod common;

#[test]
fn timeout_stops_grandchild_and_reports_both_streams() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    // The outer shell models `finchc run` waiting for its program. Both
    // inherit stdin. Its peer sees EOF only after both processes exit.
    let (mut peer, input) = UnixStream::pair().expect("stdin socket");
    peer.set_read_timeout(Some(Duration::from_secs(1)))
        .expect("bound EOF check");
    let message = common::try_run_bounded(
        Command::new("/bin/sh")
            .args([
                "-c",
                "echo parent; /bin/sh -c 'echo grandchild >&2; exec sleep 5'; exit 0",
            ])
            .stdin(OwnedFd::from(input)),
        Duration::from_secs(1),
    )
    .expect_err("expected process timeout");
    assert!(message.contains("timed out"), "{message}");
    assert!(message.contains("stdout tail: parent"), "{message}");
    assert!(message.contains("stderr tail: grandchild"), "{message}");
    assert_eq!(peer.read(&mut [0]).expect("grandchild still alive"), 0);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Suite {
    Normal,
    Heavy,
    #[cfg(target_os = "macos")]
    Leaks {
        heavy: bool,
    },
}

impl Suite {
    fn heavy(self) -> bool {
        match self {
            Self::Normal => false,
            Self::Heavy => true,
            #[cfg(target_os = "macos")]
            Self::Leaks { heavy } => heavy,
        }
    }
}

#[cfg(target_os = "macos")]
fn check_leaks(binary: &std::path::Path, summary: &str, case: &str, heavy: bool) {
    // leaks returns the scanner's status even if the program exited with an
    // error. Require the exact output of a successful direct run as well.
    let output = common::try_run_bounded(
        Command::new("/usr/bin/leaks")
            .args(["--quiet", "--atExit", "--"])
            .arg(binary)
            .args(heavy.then_some("--heavy"))
            .current_dir(binary.parent().expect("build directory")),
        if heavy {
            Duration::from_secs(180)
        } else {
            common::PROGRAM_LIMIT
        },
    )
    .unwrap_or_else(|message| panic!("{case} leak scan: {message}"));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let clean = stdout.strip_prefix(summary).is_some_and(|report| {
        let mut lines = report.trim_end().lines();
        let Some((pid, counts)) = lines
            .next()
            .and_then(|s| s.strip_prefix("Process ")?.split_once(": "))
        else {
            return false;
        };
        // Locally linked executables may trigger a content-visibility warning.
        // A warning alone is never evidence that the scan ran to completion.
        pid.parse::<u32>().is_ok()
            && counts.contains(" nodes malloced for ")
            && lines.next().is_some_and(|line| {
                line == format!("Process {pid}: 0 leaks for 0 total leaked bytes.")
            })
            && lines.next().is_none()
            && (stderr.is_empty()
                || (stderr.trim_end().lines().count() == 1
                    && stderr.starts_with(&format!("Process {pid} is not debuggable."))))
    });
    assert!(
        output.status.success() && clean,
        "{case}: leaks returned {}\nstdout head: {}\nstderr tail: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout[..output.stdout.len().min(4096)]),
        String::from_utf8_lossy(&output.stderr[output.stderr.len().saturating_sub(4096)..]),
    );
}

fn compare_profiles(name: &str, source: &str, suite: Suite, runs: usize) {
    let heavy = suite.heavy();
    let mut reference = None;
    for release in [false, true] {
        let profile = if release { "optimized" } else { "debug" };
        println!("{suite:?} {name} {profile} build (runs={runs})");
        let (dir, binary) = common::build_finch_profile(name, source, release);
        // Reuse the executable but start a fresh scheduler for every run.
        for run in 1..=runs {
            let case = format!("{suite:?} {name} {profile} run {run}");
            let start = Instant::now();
            let output = common::try_run_bounded(
                Command::new(&binary)
                    .args(heavy.then_some("--heavy"))
                    .current_dir(dir.path()),
                common::PROGRAM_LIMIT,
            )
            .unwrap_or_else(|message| panic!("{case}: {message}"));
            let elapsed = start.elapsed();
            assert!(
                output.status.success() && output.stderr.is_empty(),
                "{case}: {output:?}"
            );
            let summary = String::from_utf8(output.stdout)
                .unwrap_or_else(|error| panic!("{case}: invalid UTF-8 summary: {error}"));
            assert!(
                summary.starts_with(&format!("ok {name} ")) && summary.lines().count() == 1,
                "{case} did not report completion: {summary:?}"
            );
            if let Some(expected) = &reference {
                assert_eq!(&summary, expected, "{case} produced a different answer");
            }
            #[cfg(target_os = "macos")]
            if let Suite::Leaks { .. } = suite {
                check_leaks(&binary, &summary, &case, heavy);
            }
            println!("{case} {elapsed:?} {}", summary.trim_end());
            reference = Some(summary);
        }
    }
}

// One frame can skip an entire guard page if a check runs after its
// prologue. Construct a 256 KiB value, suspend and read both ends.
#[test]
fn a_single_oversized_frame_grows_before_the_native_prologue() {
    let mut source = String::from("import tasks\nstruct Chunk0 { let word: Int }\n");
    let mut build = String::from("    let x0 = Chunk0(word: seed)\n");
    for i in 1..=15 {
        let prior = i - 1;
        writeln!(
            source,
            "struct Chunk{i} {{ let left: Chunk{prior}; let right: Chunk{prior} }}"
        )
        .expect("write wide type");
        writeln!(
            build,
            "    let x{i} = Chunk{i}(left: x{prior}, right: x{prior})"
        )
        .expect("write wide value");
    }
    let left = ".left".repeat(15);
    let right = ".right".repeat(15);
    writeln!(
        source,
        r#"func wide(_ seed: Int) -> Int {{
{build}    tasks.yieldNow()
    return x15{left}.word + x15{right}.word
}}
func main() {{
    par let first = wide(21)
    par let second = wide(42)
    precondition(first == 42 && second == 84)
    print("ok wide_frame 262144")
}}"#
    )
    .expect("write test");
    compare_profiles("wide_frame", &source, Suite::Normal, 1);
}

/// Scale the source as well as the data. Selecting the right overload after
/// skipping dozens of labels must not require enumerating their power set.
/// Neither should checking the present and absent paths of a long chain.
fn call_shapes(heavy: bool) -> String {
    // Leave one parameter for the required suffix that selects an overload.
    let width = 31;
    let (depth, ring, links) = if heavy { (512, 128, 48) } else { (128, 32, 36) };
    let mut source = String::from("import process\n");
    let mut defaults = String::new();
    for i in 0..width {
        write!(defaults, "item{i}: Int = {i}, ").expect("write defaults");
    }
    let middle = width / 2;
    let last = width - 1;
    for (label, op) in [("at", "+"), ("from", "-")] {
        writeln!(source,
            "func select({defaults}{label}: Int) -> Int {{ item0 + item{middle} + item{last} {op} {label} }}",
        ).expect("write overload");
    }
    for i in 0..depth {
        writeln!(
            source,
            "func hop{i}(_ n: Int) -> Int {{ hop{}(n) + 1 }}",
            i + 1
        )
        .expect("write chain");
    }
    writeln!(source, "func hop{depth}(_ n: Int) -> Int {{ n }}").expect("write leaf");
    for i in 0..ring {
        writeln!(
            source,
            "func ring{i}(_ n: Int) -> Int {{
    if n == 0 {{ return {i} }}
    return ring{}(n - 1)
}}",
            (i + 1) % ring
        )
        .expect("write cycle");
    }

    // Each surviving link evaluates its argument once. A missing receiver
    // must discard the entire suffix, including the calls to tick().
    let chain = "?.next(counter.tick())".repeat(links);
    writeln!(
        source,
        r#"class Counter {{ var count: Int = 0 }}
impl Counter {{
    func tick() -> Int {{
        self.count += 1
        return self.count
    }}
}}
struct Step {{ let stop: Int }}
impl Step {{
    func next(_ n: Int) -> Step? {{
        if n == self.stop {{ return nil }}
        return .some(self)
    }}
}}
func walk(_ start: Step?, _ counter: Counter) -> Step? {{
    start{chain}
}}
func main() {{
    precondition(process.args().contains("--heavy") == {heavy})
    let a = select(item0: 5, at: 9)
    let b = select(item{middle}: 17, item{last}: 23, from: 7)
    precondition(a == {selected} && b == 33)
    precondition(hop0(b) == {end})
    precondition(ring0({steps}) == 7)
    let counter = Counter()
    precondition(walk(nil, counter).isNone && counter.count == 0)
    precondition(walk(.some(Step(stop: 11)), counter).isNone && counter.count == 11)
    counter.count = 0
    precondition(walk(.some(Step(stop: 99)), counter)?.stop == .some(99))
    precondition(counter.count == {links})
    print("ok call_shapes labels={width} helpers={depth} cycle={ring} links={links}")
}}"#,
        selected = 5 + middle + last + 9,
        end = depth + 33,
        steps = ring * 2 + 7
    )
    .expect("write assertions");
    source
}

// Heavy, ordinary and leak tests can run minutes apart in one test process.
// Read the source once so each profile compares the same version of a case.
fn load_cases() -> Vec<(String, String)> {
    let stress = common::workspace_root().join("stress");
    let mut inputs: Vec<_> = [&stress, &stress.join("stacks")]
        .into_iter()
        .flat_map(|dir| fs::read_dir(dir).expect("read stress directory"))
        .map(|entry| entry.expect("read stress case").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "finch"))
        .collect();
    inputs.sort();
    assert!(!inputs.is_empty(), "missing Finch stress programs");
    let mut names = std::collections::HashSet::new();
    inputs
        .into_iter()
        .map(|input| {
            let name = input
                .file_stem()
                .and_then(|s| s.to_str())
                .expect("case name");
            assert_ne!(
                name, "call_shapes",
                "reserved for the generated stress case"
            );
            assert!(names.insert(name.to_owned()), "duplicate workload {name}");
            let source = fs::read_to_string(&input).expect("read Finch input");
            (name.to_owned(), source)
        })
        .collect()
}

// A checkout that loses a workload must not quietly run a smaller suite.
// The replay table is already an index, so keep just one list of filenames.
#[test]
fn documented_workloads_are_present() {
    let dir = common::workspace_root().join("stress");
    let index = fs::read_to_string(dir.join("README.md")).expect("read stress index");
    let links: Vec<_> = index
        .split("](")
        .skip(1)
        .filter_map(|link| link.split_once(')'))
        .map(|(target, _)| target)
        .filter(|target| target.ends_with(".finch"))
        .collect();
    assert!(!links.is_empty(), "no Finch programs in stress index");
    for target in links {
        assert!(dir.join(target).is_file(), "missing workload {target}");
    }
}

fn run_suite(suite: Suite) {
    let runs = match std::env::var_os("FINCH_STRESS_RUNS") {
        Some(value) => value
            .to_str()
            .and_then(|s| s.parse::<NonZeroUsize>().ok())
            .unwrap_or_else(|| {
                panic!("FINCH_STRESS_RUNS must be a positive integer, got {value:?}")
            })
            .get(),
        None if suite == Suite::Heavy => 3,
        None => 1,
    };
    static CASES: OnceLock<Vec<(String, String)>> = OnceLock::new();
    let cases = CASES.get_or_init(load_cases);
    let generated = ("call_shapes".to_owned(), call_shapes(suite.heavy()));
    let mut inputs = std::iter::once(&generated).chain(cases);
    if let Some(filter) = std::env::var_os("FINCH_STRESS_CASE") {
        let (name, source) = inputs.find(|(name, _)| filter == name.as_str())
            .unwrap_or_else(|| panic!("unknown FINCH_STRESS_CASE {filter:?}, use a file stem from stress/ or call_shapes"));
        return compare_profiles(name, source, suite, runs);
    }
    for (name, source) in inputs {
        compare_profiles(name, source, suite, runs);
    }
}

#[test]
fn native_stress() {
    run_suite(Suite::Normal);
}

#[test]
#[ignore = "larger inputs with three native runs per profile by default"]
fn heavy_stress() {
    run_suite(Suite::Heavy);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "run every normal workload under macOS leaks in both profiles"]
fn native_leaks() {
    run_suite(Suite::Leaks { heavy: false });
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "run every heavy workload under macOS leaks in both profiles"]
fn heavy_leaks() {
    run_suite(Suite::Leaks { heavy: true });
}
