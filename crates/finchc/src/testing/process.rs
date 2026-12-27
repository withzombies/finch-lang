//! One case in a process of its own, with a temporary folder of its own.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use finch_abi::symbols::{TEST_CASE_INDEX_ENV, TEST_CASE_PROGRESS_ENV};
use finch_abi::test_case::limit_text;
use finch_syntax::ast::TestOptions;

use super::outcome::Outcome;
use crate::live;

#[derive(PartialEq)]
pub(super) struct Finished {
    pub outcome: Outcome,
    /// Both standard streams, in the order in which they were written.
    pub output: String,
}

/// The program cancels its case at the limit. Then the case has this long for
/// its cleanup before its process is stopped.
const GRACE: Duration = Duration::from_secs(5);

/// The most output that a failure shows. The end tells more than the start.
const OUTPUT_LIMIT: u64 = 1 << 20;
/// Each case notes a few short texts, so more than this is damaged.
const LOG_LIMIT: u64 = 16 << 20;

/// Run the case `index` of `program`. Its files stand in `folder` and are gone
/// afterwards. A case that cannot even start has failed.
pub(super) fn run_case(
    program: &Path,
    index: usize,
    options: &TestOptions,
    folder: &Path,
) -> Finished {
    let files = CaseFiles::new(folder);
    files
        .run(folder, program, index, options)
        .unwrap_or_else(|error| Finished {
            outcome: Outcome::Failed(vec![format!("could not run the test: {error}")]),
            output: String::new(),
        })
}

/// The names are short, because the path of a socket has little room.
struct CaseFiles {
    temporary: PathBuf,
    /// The runner and the program each have their files beside the folder of
    /// the test, so that the test finds it empty.
    log: PathBuf,
    output: PathBuf,
}

impl CaseFiles {
    fn new(folder: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        Self {
            temporary: folder.join(number.to_string()),
            log: folder.join(format!("{number}.log")),
            output: folder.join(format!("{number}.out")),
        }
    }

    fn run(
        &self,
        folder: &Path,
        program: &Path,
        index: usize,
        options: &TestOptions,
    ) -> io::Result<Finished> {
        fs::create_dir(&self.temporary)?;
        File::create_new(&self.log)?;
        // One file for both streams keeps their order. It also cannot block
        // the runner, as a pipe does that a left-over process holds open.
        let output = File::options()
            .append(true)
            .create_new(true)
            .open(&self.output)?;
        let limit = Duration::from_millis(options.limit_ms);
        let mut command = Command::new(program);
        command
            .env(TEST_CASE_INDEX_ENV, (index + 1).to_string())
            .env(TEST_CASE_PROGRESS_ENV, &self.log)
            .env("TMPDIR", &self.temporary)
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(output);
        let files = vec![self.output.clone(), self.log.clone()];
        let ended = live::run(folder, files, &mut command, Some(limit + GRACE))?;
        let late = ended.was_late.then(|| {
            format!(
                "the test did not end within {} seconds after its limit of {}, so its process was stopped",
                GRACE.as_secs(),
                limit_text(options.limit_ms)
            )
        });
        // Look at the size and not at who ended the process. A case that is done
        // before the runner looks has to get the same answer.
        let too_large = [(&self.output, "printed"), (&self.log, "recorded")]
            .into_iter()
            .find(|(file, _)| live::is_too_large(file))
            .map(|(_, what)| {
                let most = live::FILE_LIMIT >> 20;
                format!("the test {what} more than {most} MiB, so its process was stopped")
            });
        let log = last_bytes(&self.log, LOG_LIMIT)?;
        let outcome = Outcome::read(index, &log, ended.status, too_large.or(late));
        let output = match outcome {
            Outcome::Failed(_) => {
                String::from_utf8_lossy(&last_bytes(&self.output, OUTPUT_LIMIT)?).into_owned()
            }
            Outcome::Passed | Outcome::Skipped(_) => String::new(),
        };
        Ok(Finished { outcome, output })
    }
}

impl Drop for CaseFiles {
    fn drop(&mut self) {
        // What cannot go now goes with the folder of the whole run.
        let _ = fs::remove_file(&self.log);
        let _ = fs::remove_file(&self.output);
        let _ = fs::remove_dir_all(&self.temporary);
    }
}

fn last_bytes(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(limit)))?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}
