//! What became of a case, read from the records that its process left.

use std::process::ExitStatus;

use finch_abi::test_case::{RecordKind, split_record};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    /// The reason that the case gave.
    Skipped(String),
    /// Every failed check, and why the process stopped if it did.
    Failed(Vec<String>),
}

impl Outcome {
    /// Two runs of a case together. The first failure counts most, then the
    /// first skip.
    pub(super) fn and(self, later: Self) -> Self {
        match (&self, &later) {
            (Self::Failed(_), _) | (_, Self::Passed) => self,
            (_, Self::Failed(_)) | (Self::Passed, _) => later,
            (Self::Skipped(_), Self::Skipped(_)) => self,
        }
    }

    /// Judge the case `index` by its records in `log` and the end of its
    /// process. Only a case that says so has passed. Everything else is a
    /// failure, also a program that ended early with success. `stopped` says
    /// why the runner itself ended the process.
    pub(super) fn read(
        index: usize,
        log: &[u8],
        status: ExitStatus,
        stopped: Option<String>,
    ) -> Self {
        // A process that is stopped can leave half of a record.
        let Some(records) = Records::read(index, log) else {
            return Self::Failed(vec![stopped.unwrap_or_else(|| {
                format!("the test program left damaged records and ended: {status}")
            })]);
        };
        let mut reasons = records.reasons;
        if stopped.is_none() && status.success() && records.finished && reasons.is_empty() {
            return records.skipped.map_or(Self::Passed, Self::Skipped);
        }
        // A failed check says enough, but a signal comes on top of it.
        if let Some(why) = stopped {
            reasons.push(why);
        } else if reasons.is_empty() {
            let when = if records.finished {
                " after the test"
            } else {
                ""
            };
            reasons.push(format!("the test program ended{when}: {status}"));
        } else if status.code().is_none() {
            reasons.push(status.to_string());
        }
        Self::Failed(reasons)
    }
}

#[derive(Default)]
struct Records {
    finished: bool,
    skipped: Option<String>,
    reasons: Vec<String>,
}

impl Records {
    /// `None` if a record is torn or belongs to another case.
    fn read(index: usize, mut log: &[u8]) -> Option<Self> {
        let mut records = Self::default();
        let mut started = false;
        while !log.is_empty() {
            let (kind, text, rest) = split_record(log)?;
            log = rest;
            let reason = || String::from_utf8_lossy(text).into_owned();
            match kind {
                // One past the case says that it returned.
                RecordKind::Started => {
                    let expected = index + usize::from(started);
                    if records.finished || text != (expected as i64).to_le_bytes() {
                        return None;
                    }
                    records.finished = started;
                    started = true;
                }
                _ if !started => return None,
                RecordKind::Failed | RecordKind::Stopped => records.reasons.push(reason()),
                RecordKind::Skipped => records.skipped = records.skipped.or_else(|| Some(reason())),
            }
        }
        Some(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_abi::test_case::record_header;
    use std::os::unix::process::ExitStatusExt;

    fn log(records: &[(RecordKind, &[u8])]) -> Vec<u8> {
        let mut log = Vec::new();
        for (kind, text) in records {
            log.extend(record_header(*kind, u32::try_from(text.len()).unwrap()));
            log.extend(*text);
        }
        log
    }

    #[test]
    fn only_a_case_that_says_so_has_passed() {
        use RecordKind::*;
        let [ok, failed, killed] = [0, 1 << 8, 9].map(ExitStatus::from_raw);
        let [begin, end, other] = [1_i64, 2, 3].map(i64::to_le_bytes);
        let read =
            |records: &[(RecordKind, &[u8])], status| Outcome::read(1, &log(records), status, None);
        let reasons =
            |texts: &[&str]| Outcome::Failed(texts.iter().map(|text| (*text).to_owned()).collect());
        let ended = |when: &str, status: ExitStatus| {
            reasons(&[&format!("the test program ended{when}: {status}")])
        };
        let (begin, end) = ((Started, &begin[..]), (Started, &end[..]));
        assert_eq!(read(&[begin, end], ok), Outcome::Passed);
        let skip = Outcome::Skipped("no server".to_owned());
        assert_eq!(read(&[begin, (Skipped, b"no server"), end], ok), skip);

        // It called exit, never started or crashed on its way out.
        assert_eq!(read(&[begin], ok), ended("", ok));
        assert_eq!(read(&[], failed), ended("", failed));
        assert_eq!(read(&[], ok), ended("", ok));
        assert_eq!(
            read(&[begin, end], killed),
            ended(" after the test", killed)
        );
        // A failure wins over a skip and over success.
        assert_eq!(
            read(
                &[begin, (Failed, b"one"), (Skipped, b"x"), (Stopped, b"trap")],
                killed
            ),
            reasons(&["one", "trap", &killed.to_string()])
        );
        assert_eq!(read(&[begin, (Failed, b"one")], failed), reasons(&["one"]));
        assert_eq!(read(&[begin, (Failed, b"one"), end], ok), reasons(&["one"]));

        let damaged = reasons(&[&format!(
            "the test program left damaged records and ended: {ok}"
        )]);
        for records in [
            &[end][..],
            &[begin, begin],
            &[begin, end, (Started, &other)],
            &[(Failed, b"early")],
        ] {
            assert_eq!(read(records, ok), damaged);
        }
        let mut torn = log(&[begin, end]);
        torn.pop();
        assert_eq!(Outcome::read(1, &torn, ok, None), damaged);

        let late = |log: &[u8]| Outcome::read(1, log, killed, Some("late".into()));
        assert_eq!(late(&torn), reasons(&["late"]));
        assert_eq!(late(&log(&[begin, end])), reasons(&["late"]));
        let noted = log(&[begin, (Failed, b"limit")]);
        assert_eq!(late(&noted), reasons(&["limit", "late"]));
    }

    #[test]
    fn a_failure_counts_most_and_the_first_one_stays() {
        let skip = |why: &str| Outcome::Skipped(why.to_owned());
        let fail = |why: &str| Outcome::Failed(vec![why.to_owned()]);
        for (first, later, both) in [
            (Outcome::Passed, skip("a"), skip("a")),
            (skip("a"), Outcome::Passed, skip("a")),
            (skip("a"), skip("b"), skip("a")),
            (skip("a"), fail("b"), fail("b")),
            (fail("a"), fail("b"), fail("a")),
            (fail("a"), Outcome::Passed, fail("a")),
        ] {
            assert_eq!(first.and(later), both);
        }
    }
}
