//! A suite is linked once. Opt-in parallel execution runs each case in an
//! independent process so a failing expectation cannot abort another case.

use std::io::{self, Read};
use std::ops::Range;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use finch_abi::symbols::{TEST_CASE_INDEX_ENV, TEST_CASE_PROGRESS_ENV};
use finch_mir::lower_hir::serial_test_selector;
use tempfile::NamedTempFile;

/// The package runner retains output for SuiteResult. The single-file CLI
/// inherits all three standard streams in serial mode, including terminal state.
#[derive(Clone, Copy)]
pub enum TestOutput {
    Capture,
    Interactive,
}

/// A single process runs the cases in this range. On failure the last
/// started case failed, and all preceding cases returned normally.
pub struct CaseBatch {
    pub cases: Range<usize>,
    pub output: Output,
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
        for (index, output) in run_parallel_cases(binary, count, workers)?
            .into_iter()
            .enumerate()
        {
            report(CaseBatch {
                cases: index..index + 1,
                output,
            });
        }
        return Ok(());
    }

    // Keep control data off both standard streams. Children append to the
    // same private file. The parent reads only the new records after each
    // process exits, then removes the file even if the harness failed.
    let mut progress = NamedTempFile::new_in(binary.parent().unwrap_or(Path::new(".")))?;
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
        let end = batch_end(first, count, &mut progress, &output)?;
        report(CaseBatch {
            cases: first..end,
            output,
        });
        first = end;
    }
    Ok(())
}

/// An aborted run must report at least one case. A normal return must also
/// report the final index one past the end. Read at most one record beyond
/// that limit, so malformed progress cannot cause an unbounded allocation.
fn batch_end(first: usize, count: usize, log: impl Read, output: &Output) -> io::Result<usize> {
    let remaining = count - first;
    let mut data = Vec::new();
    log.take(((remaining + 2) * size_of::<i64>()) as u64)
        .read_to_end(&mut data)?;
    let entries = data.chunks(size_of::<i64>());
    let records = entries.len();
    let ordered = entries
        .enumerate()
        .all(|(i, bytes)| bytes == ((first + i) as i64).to_le_bytes());
    if ordered {
        if output.status.success() {
            if records == remaining + 1 {
                return Ok(count);
            }
        } else if (1..=remaining).contains(&records) {
            return Ok(first + records);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "test harness exited without valid progress at case {} ({}):\n{}{}",
            first + 1,
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        ),
    ))
}

/// Run up to `workers` cases concurrently. Return results in harness order,
/// independent of completion order, without mutating the parent environment.
fn run_parallel_cases(binary: &Path, count: usize, workers: usize) -> io::Result<Vec<Output>> {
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
                    let output = Command::new(binary)
                        .env(TEST_CASE_INDEX_ENV, (index + 1).to_string())
                        .env_remove(TEST_CASE_PROGRESS_ENV)
                        .output();
                    results.push((index, output));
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
        results.into_iter().map(|(_, output)| output).collect()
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

    #[test]
    fn serial_progress_rejects_stale_partial_and_missing_records() -> io::Result<()> {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;
        let mut output = Output {
            status: ExitStatus::from_raw(1 << 8),
            stdout: vec![],
            stderr: vec![],
        };
        let started = 1_i64.to_le_bytes();
        let finished = 2_i64.to_le_bytes();
        assert_eq!(batch_end(1, 2, &started[..], &output)?, 2);
        assert!(batch_end(1, 2, &started[..7], &output).is_err());
        assert!(batch_end(1, 2, &0_i64.to_le_bytes()[..], &output).is_err());
        output.status = ExitStatus::from_raw(0);
        assert!(batch_end(1, 2, &started[..], &output).is_err());
        let complete = [started, finished].concat();
        assert_eq!(batch_end(1, 2, &complete[..], &output)?, 2);
        Ok(())
    }
}
