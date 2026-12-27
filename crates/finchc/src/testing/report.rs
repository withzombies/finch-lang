//! What a run prints: a line for each case, and its failures again at the end.

use std::io::{self, Write as _};

use super::{CaseReport, Outcome};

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
    /// How a test that draws values came to its failure.
    how: String,
    reasons: Vec<String>,
}

impl Tally {
    /// Print what became of a case and count it. Only a failure shows what the
    /// case printed. `suite` tells tests of the same name apart.
    pub fn report(&mut self, suite: Option<&str>, case: CaseReport<'_>) -> io::Result<()> {
        let name = case.name;
        let mut out = io::stdout().lock();
        match case.outcome {
            Outcome::Passed => {
                self.passed += 1;
                writeln!(out, "test {name} ... ok")
            }
            Outcome::Skipped(why) => {
                self.skipped += 1;
                writeln!(out, "test {name} ... skipped: {why}")
            }
            Outcome::Failed(mut reasons) => {
                if case.runs > 1 {
                    let (failed, runs) = (case.failed_runs, case.runs);
                    reasons.insert(0, format!("{failed} of {runs} runs failed. The first one:"));
                }
                writeln!(out, "test {name} ... FAILED{}", case.how)?;
                out.flush()?;
                let mut err = io::stderr().lock();
                err.write_all(case.output.as_bytes())?;
                if !case.output.is_empty() && !case.output.ends_with('\n') {
                    writeln!(err)?;
                }
                self.failures.push(Failure {
                    name: name.to_owned(),
                    suite: suite.map(str::to_owned),
                    how: case.how,
                    reasons,
                });
                Ok(())
            }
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
            out.push_str(&failure.how);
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
