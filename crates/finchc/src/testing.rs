//! A suite is linked once. Opt-in parallel execution runs each case in an
//! independent process so a failing expectation cannot abort another case.

use std::io::{self, Read};
use std::ops::Range;
use std::path::Path;
use std::process::{Command, ExitStatus, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use finch_abi::symbols::{TEST_CASE_INDEX_ENV, TEST_CASE_PROGRESS_ENV};
use finch_abi::test_case::{RecordKind, split_record};
use finch_mir::lower_hir::serial_test_selector;
use tempfile::NamedTempFile;

/// The package runner retains output for SuiteResult. The single-file CLI
/// inherits all three standard streams in serial mode, including terminal state.
#[derive(Clone, Copy)]
pub enum TestOutput {
    Capture,
    Interactive,
}

/// What became of one case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    /// The reason that the case gave.
    Skipped(String),
    /// Every failed check, and why the process stopped if it did.
    Failed(Vec<String>),
}

/// The cases that one process ran, in order, from the case `first` on. Only
/// the last one can have failed.
pub struct CaseBatch {
    pub first: usize,
    pub outcomes: Vec<Outcome>,
    pub output: Output,
}

/// The counts of a run, and the failures to repeat at its end.
#[derive(Default)]
pub struct Tally {
    pub passed: usize,
    pub skipped: usize,
    failures: Vec<Failure>,
}

struct Failure {
    name: String,
    suite: Option<String>,
    reasons: Vec<String>,
}

impl Tally {
    /// `suite` tells tests of the same name apart.
    pub fn add(&mut self, name: &str, suite: Option<&str>, outcome: Outcome) {
        match outcome {
            Outcome::Passed => self.passed += 1,
            Outcome::Skipped(_) => self.skipped += 1,
            Outcome::Failed(reasons) => self.failures.push(Failure {
                name: name.to_owned(),
                suite: suite.map(str::to_owned),
                reasons,
            }),
        }
    }

    pub fn failed(&self) -> usize {
        self.failures.len()
    }

    /// Whether the run counts as a success.
    pub fn is_ok(&self, deny_skips: bool) -> bool {
        self.failures.is_empty() && !(deny_skips && self.skipped > 0)
    }

    pub fn append(&mut self, other: Self) {
        self.passed += other.passed;
        self.skipped += other.skipped;
        self.failures.extend(other.failures);
    }

    /// The failures once more. After a long run nobody finds them above.
    pub fn repeated(&self) -> String {
        let mut out = String::new();
        if !self.failures.is_empty() {
            out.push_str("failures:\n");
        }
        for failure in &self.failures {
            out.push_str("\ntest ");
            out.push_str(&failure.name);
            if let Some(suite) = &failure.suite {
                out.push_str(", ");
                out.push_str(suite);
            }
            out.push('\n');
            for line in failure.reasons.iter().flat_map(|reason| reason.lines()) {
                out.push_str("  ");
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }
}

/// Start the entire suite in a shared process by default. A trap kills that
/// process, so restart only the untouched suffix. Every accepted batch must
/// advance by at least one case, even if the harness itself malfunctions.
pub fn run_cases(
    binary: &Path,
    count: usize,
    workers: Option<usize>,
    mode: TestOutput,
    mut report: impl FnMut(CaseBatch),
) -> io::Result<()> {
    if count == 0 {
        return Ok(());
    }
    if let Some(workers) = workers.filter(|n| *n > 1) {
        for (first, (output, outcomes)) in run_parallel_cases(binary, count, workers)?
            .into_iter()
            .enumerate()
        {
            report(CaseBatch {
                first,
                outcomes,
                output,
            });
        }
        return Ok(());
    }

    // Keep control data off both standard streams. Children append to the
    // same private file. The parent reads only the new records after each
    // process exits, then removes the file even if the harness failed.
    let mut progress = NamedTempFile::new_in(directory(binary))?;
    let mut first = 0;
    while first < count {
        let mut cmd = Command::new(binary);
        cmd.env(
            TEST_CASE_INDEX_ENV,
            serial_test_selector(count, first).to_string(),
        )
        .env(TEST_CASE_PROGRESS_ENV, progress.path());
        let output = match mode {
            TestOutput::Capture => cmd.output()?,
            TestOutput::Interactive => Output {
                status: cmd.status()?,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        };
        let outcomes = outcomes(first..count, &mut progress, &output)?;
        let ran = outcomes.len();
        report(CaseBatch {
            first,
            outcomes,
            output,
        });
        first += ran;
    }
    Ok(())
}

fn directory(binary: &Path) -> &Path {
    binary.parent().unwrap_or(Path::new("."))
}

/// The most that one process can tell its runner. Each case notes at most a
/// few short texts, so more than this comes from a broken program.
const LOG_LIMIT: u64 = 256 << 20;

/// What became of the cases of one process. Its records name each case that
/// started, in the order of `cases`. After a success the last one is one past
/// the end. An aborted run must have started at least one case.
fn outcomes(cases: Range<usize>, log: impl Read, output: &Output) -> io::Result<Vec<Outcome>> {
    let mut data = Vec::new();
    log.take(LOG_LIMIT).read_to_end(&mut data)?;
    read_outcomes(&cases, &data, output.status).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "test harness exited without valid progress at case {} ({}):\n{}{}",
                cases.start + 1,
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            ),
        )
    })
}

fn read_outcomes(cases: &Range<usize>, mut log: &[u8], status: ExitStatus) -> Option<Vec<Outcome>> {
    let mut outcomes: Vec<Outcome> = Vec::new();
    let mut finished = false;
    while !log.is_empty() {
        let (kind, text, rest) = split_record(log)?;
        log = rest;
        let reason = || String::from_utf8_lossy(text).into_owned();
        match (kind, outcomes.last_mut()) {
            (RecordKind::Started, _) => {
                let index = cases.start + outcomes.len();
                if finished || text != (index as i64).to_le_bytes() {
                    return None;
                }
                finished = index == cases.end;
                if !finished {
                    outcomes.push(Outcome::Passed);
                }
            }
            (RecordKind::Failed | RecordKind::Stopped, Some(Outcome::Failed(reasons))) => {
                reasons.push(reason());
            }
            (RecordKind::Failed | RecordKind::Stopped, Some(last)) => {
                *last = Outcome::Failed(vec![reason()]);
            }
            (RecordKind::Skipped, Some(last @ Outcome::Passed)) => {
                *last = Outcome::Skipped(reason());
            }
            // A failure counts more than a skip.
            (RecordKind::Skipped, Some(_)) => {}
            // It never got as far as a case.
            (_, None) => return None,
        }
    }
    if status.success() {
        let failed = outcomes
            .iter()
            .any(|outcome| matches!(outcome, Outcome::Failed(_)));
        return (finished && !failed).then_some(outcomes);
    }
    // The process ended after the last case it started, which did not.
    let last = outcomes.last_mut().filter(|_| !finished)?;
    let stopped = status.code().is_none();
    match last {
        Outcome::Failed(reasons) if stopped => reasons.push(status.to_string()),
        Outcome::Failed(_) => {}
        _ => *last = Outcome::Failed(vec![format!("the test program ended: {status}")]),
    }
    Some(outcomes)
}

/// Run a single case in a process of its own.
fn run_case(binary: &Path, index: usize) -> io::Result<(Output, Vec<Outcome>)> {
    let mut progress = NamedTempFile::new_in(directory(binary))?;
    let output = Command::new(binary)
        .env(TEST_CASE_INDEX_ENV, (index + 1).to_string())
        .env(TEST_CASE_PROGRESS_ENV, progress.path())
        .output()?;
    let outcomes = outcomes(index..index + 1, &mut progress, &output)?;
    Ok((output, outcomes))
}

/// Run up to `workers` cases concurrently. Return results in harness order,
/// independent of completion order, without mutating the parent environment.
fn run_parallel_cases(
    binary: &Path,
    count: usize,
    workers: usize,
) -> io::Result<Vec<(Output, Vec<Outcome>)>> {
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..workers.max(1).min(count) {
            handles.push(thread::Builder::new().spawn_scoped(scope, || {
                let mut results = Vec::new();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= count {
                        break;
                    }
                    results.push((index, run_case(binary, index)));
                }
                results
            })?);
        }
        let mut results = Vec::with_capacity(count);
        for handle in handles {
            results.extend(
                handle
                    .join()
                    .map_err(|_| io::Error::other("test worker failed"))?,
            );
        }
        results.sort_unstable_by_key(|(index, _)| *index);
        results.into_iter().map(|(_, result)| result).collect()
    })
}

pub fn set_worker_count(workers: &mut Option<usize>, value: &str) -> Result<(), &'static str> {
    if workers.is_some() {
        return Err("choose one of --serial or --jobs <count>");
    }
    *workers = value.parse::<usize>().ok().filter(|n| *n > 0);
    if workers.is_none() {
        return Err("--jobs expects a positive integer");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_abi::test_case::record_header;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_broken_harness_stops_on_missing_progress() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let binary = temp.path().join("broken");
        let attempts = binary.with_extension("attempts");
        fs::write(
            &binary,
            r#"#!/bin/sh
echo run >> "$0.attempts"
echo 'test a ...'
printf '\036finch-test:0\037\n'
printf '\036finch-test:1\037\n' >&2
echo 'startup failed' >&2
exit 1
"#,
        )?;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))?;
        let mut batches = 0;
        let status = run_cases(&binary, 2, None, TestOutput::Capture, |_| batches += 1);
        assert!(status.is_err_and(|e| {
            e.kind() == io::ErrorKind::InvalidData && e.to_string().contains("startup failed")
        }));
        assert_eq!(batches, 0);
        assert_eq!(fs::read_to_string(attempts)?, "run\n");
        assert_eq!(
            fs::read_dir(temp.path())?.count(),
            2,
            "progress file leaked"
        );
        Ok(())
    }

    fn log(records: &[(RecordKind, &[u8])]) -> Vec<u8> {
        let mut log = Vec::new();
        for (kind, text) in records {
            log.extend(record_header(*kind, u32::try_from(text.len()).unwrap()));
            log.extend(*text);
        }
        log
    }

    #[test]
    fn progress_rejects_stale_partial_and_missing_records() {
        use RecordKind::*;
        use std::os::unix::process::ExitStatusExt;
        let ok = ExitStatus::from_raw(0);
        let failed = ExitStatus::from_raw(1 << 8);
        let killed = ExitStatus::from_raw(9);
        let [first, second, third] = [1_i64, 2, 3].map(i64::to_le_bytes);
        let read =
            |records: &[(RecordKind, &[u8])], status| read_outcomes(&(1..3), &log(records), status);
        let reasons =
            |texts: &[&str]| Outcome::Failed(texts.iter().map(|text| (*text).to_owned()).collect());
        let all = [(Started, &first[..]), (Started, &second), (Started, &third)];
        assert_eq!(read(&all, ok), Some(vec![Outcome::Passed; 2]));
        // Too few, too many, out of order, or with a failure.
        assert_eq!(read(&all[..2], ok), None);
        assert_eq!(read(&all[1..], ok), None);
        assert_eq!(read(&all, failed), None);
        assert_eq!(read(&[], failed), None);
        assert_eq!(read(&[(Failed, b"why")], failed), None);
        let noted = [all[0], all[1], (Failed, b"why"), all[2]];
        assert_eq!(read(&noted, ok), None);
        let mut torn = log(&all);
        torn.pop();
        assert_eq!(read_outcomes(&(1..3), &torn, ok), None);

        let skipped = [all[0], (Skipped, b"no server"), all[1], all[2]];
        let skip = Outcome::Skipped("no server".to_owned());
        assert_eq!(
            read(&skipped, ok),
            Some(vec![skip.clone(), Outcome::Passed])
        );
        // The run ended in the second case.
        let trapped = [
            &skipped[..3],
            &[(Failed, b"one"), (Skipped, b"x"), (Stopped, b"trap")],
        ]
        .concat();
        let ended = vec![skip, reasons(&["one", "trap", &killed.to_string()])];
        assert_eq!(read(&trapped, killed), Some(ended));
        assert_eq!(read(&trapped[..4], failed).unwrap()[1], reasons(&["one"]));
        let silent = format!("the test program ended: {failed}");
        assert_eq!(read(&all[..1], failed), Some(vec![reasons(&[&silent])]));
        // A process cannot skip a case and then fail to go on.
        assert_eq!(read(&skipped[..2], failed), Some(vec![reasons(&[&silent])]));
    }
}
