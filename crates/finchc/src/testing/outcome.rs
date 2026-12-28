//! What became of a case, read from the records that its process left.

use std::collections::BTreeSet;
use std::process::ExitStatus;

use finch_abi::changes::{ChangeNote, Used, read_change_record, read_used_record};
use finch_abi::counts::read_new_record;
use finch_abi::draws::{Choice, list_from_bytes};
use finch_abi::test_case::{RecordKind, read_reached_record, split_record};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    /// The reason that the case gave.
    Skipped(String),
    /// Every failed check, and why the process stopped if it did.
    Failed(Vec<String>),
}

/// What the tries of a test that draws values left behind.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Tried {
    /// The position in the plan of the last try that began.
    pub last: usize,
    /// How many tries before the last one the test left out.
    left_out: usize,
    is_last_left_out: bool,
    /// Why it left out the latest of them.
    pub why: Option<String>,
    /// The limit ended the process.
    pub is_late: bool,
    /// The last try took too much memory.
    pub is_too_large: bool,
    /// What the last try drew, if the plan asked for that.
    pub choices: Vec<Choice>,
    /// The same for the report.
    pub drawn: Vec<String>,
    pub met: Met,
    /// Tries that reached something new, in their order.
    pub new: Vec<New>,
    /// The first choice of a saved failure that the test did not want.
    pub unfit: Option<usize>,
}

/// A try that reached something new.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct New {
    /// The numbers of all places that it came to, and the class of each count.
    pub reached: Vec<(u32, u8)>,
    pub list: Vec<Choice>,
}

/// What a test met of the changes in its program while none was in use.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Met {
    pub changes: Vec<(u32, ChangeNote)>,
    pub used: Used,
}

impl Tried {
    /// How many tries before the last one had values that the test wanted.
    pub(super) fn kept_before(&self) -> usize {
        self.last - self.left_out.min(self.last)
    }

    /// The same with the last one, if the case passed.
    pub(super) fn kept(&self) -> usize {
        self.kept_before() + usize::from(!self.is_last_left_out)
    }

    /// Add tries that came before these. Their last one is the first one here.
    pub(super) fn after(&mut self, mut earlier: Self) {
        earlier.new.append(&mut self.new);
        self.new = earlier.new;
        self.last += earlier.last;
        self.left_out += earlier.left_out;
        self.why = self.why.take().or(earlier.why);
    }

    /// Whether the test left out the last try.
    pub(super) fn is_left_out(&self) -> bool {
        self.is_last_left_out
    }

    fn begin(&mut self, position: usize) {
        self.left_out += usize::from(self.is_last_left_out);
        self.is_last_left_out = false;
        self.last = position;
        self.choices.clear();
        self.drawn.clear();
    }

    /// A text takes the place of all earlier ones but the first `count`.
    fn show(&mut self, record: &[u8]) -> Option<()> {
        let (count, text) = record.split_first_chunk()?;
        self.drawn
            .truncate(usize::try_from(u64::from_le_bytes(*count)).ok()?);
        self.drawn.push(String::from_utf8_lossy(text).into_owned());
        Some(())
    }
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
    ) -> (Self, Tried) {
        // A process that is stopped can leave half of a record.
        let Some(mut records) = Records::read(index, log) else {
            let why = stopped.unwrap_or_else(|| {
                format!("the test program left damaged records and ended: {status}")
            });
            return (Self::Failed(vec![why]), Tried::default());
        };
        let tried = std::mem::take(&mut records.tried);
        (records.judge(status, stopped), tried)
    }
}

/// The places that the records in `log` name, up to the first damaged one. The
/// rest of the log can say nothing about the case, and these still count.
pub(super) fn reached(mut log: &[u8]) -> BTreeSet<u32> {
    let mut places = BTreeSet::new();
    while let Some((kind, text, rest)) = split_record(log) {
        if kind == RecordKind::Reached {
            places.extend(read_reached_record(text));
        }
        log = rest;
    }
    places
}

impl Records {
    fn judge(self, status: ExitStatus, stopped: Option<String>) -> Outcome {
        let records = self;
        let mut reasons = records.reasons;
        if stopped.is_none() && status.success() && records.finished && reasons.is_empty() {
            return records.skipped.map_or(Outcome::Passed, Outcome::Skipped);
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
        Outcome::Failed(reasons)
    }
}

#[derive(Default)]
struct Records {
    finished: bool,
    skipped: Option<String>,
    reasons: Vec<String>,
    tried: Tried,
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
            let tried = &mut records.tried;
            match kind {
                // One past the case says that it returned.
                RecordKind::Reached => {}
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
                RecordKind::TooMuchMemory => tried.is_too_large = true,
                RecordKind::Late => tried.is_late = true,
                RecordKind::Try => {
                    let position = u64::from_le_bytes(text.try_into().ok()?);
                    tried.begin(usize::try_from(position).ok()?);
                }
                RecordKind::LeftOut => {
                    tried.is_last_left_out = true;
                    tried.why = Some(reason());
                }
                RecordKind::New => {
                    let (reached, list) = read_new_record(text)?;
                    let list = list_from_bytes(list)?;
                    tried.new.push(New { reached, list });
                }
                RecordKind::Unfit => {
                    let position = u64::from_le_bytes(text.try_into().ok()?);
                    tried.unfit = usize::try_from(position).ok();
                }
                RecordKind::Choice => tried.choices.push(Choice::read(text)?),
                RecordKind::Drawn => tried.show(text)?,
                RecordKind::Change => tried.met.changes.push(read_change_record(text)?),
                RecordKind::Used => tried.met.used = read_used_record(text)?,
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
        let read = |records: &[(RecordKind, &[u8])], status| {
            Outcome::read(1, &log(records), status, None).0
        };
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
        assert_eq!(Outcome::read(1, &torn, ok, None).0, damaged);

        let late = |log: &[u8]| Outcome::read(1, log, killed, Some("late".into())).0;
        assert_eq!(late(&torn), reasons(&["late"]));
        assert_eq!(late(&log(&[begin, end])), reasons(&["late"]));
        let noted = log(&[begin, (Failed, b"limit")]);
        assert_eq!(late(&noted), reasons(&["limit", "late"]));
    }

    #[test]
    fn a_damaged_log_keeps_the_places_before_the_damage() {
        use RecordKind::*;
        let begin = 1_i64.to_le_bytes();
        let [seven, nine] = [7, 9].map(finch_abi::test_case::reached_record);
        let records = [(Started, &begin[..]), (Reached, &seven), (Reached, &nine)];
        let mut log = log(&records);
        assert_eq!(reached(&log), BTreeSet::from([7, 9]));
        log.pop();
        assert_eq!(reached(&log), BTreeSet::from([7]));
        // A place says nothing about how the case ended.
        let (outcome, _) = Outcome::read(1, &log, ExitStatus::from_raw(9), Some("late".into()));
        assert_eq!(outcome, Outcome::Failed(vec!["late".into()]));
    }

    #[test]
    fn tries_are_counted_and_only_the_last_one_shows_its_values() {
        use RecordKind::*;
        let begin = 1_i64.to_le_bytes();
        let [first, second, third] = [0_u64, 1, 2].map(u64::to_le_bytes);
        let choice = |value| super::Choice::Int {
            low: 0,
            high: 9,
            value,
        };
        let written = |value| {
            let mut bytes = Vec::new();
            choice(value).write(&mut bytes);
            bytes
        };
        let shown = |count: u64, text: &str| [&count.to_le_bytes()[..], text.as_bytes()].concat();
        let log = log(&[
            (Started, &begin),
            (Try, &first),
            (Choice, &written(4)),
            (LeftOut, b"too small"),
            (Try, &second),
            (Try, &third),
            (Choice, &written(7)),
            (Drawn, &shown(0, "a: 1")),
            (Drawn, &shown(1, "a: 2")),
            (Drawn, &shown(2, "a: 3")),
            (Drawn, &shown(1, "b: [2, 3]")),
            (Late, b""),
            (Failed, b"late"),
        ]);
        let (outcome, tried) = Outcome::read(1, &log, ExitStatus::from_raw(1 << 8), None);
        assert_eq!(outcome, Outcome::Failed(vec!["late".into()]));
        assert_eq!([tried.last, tried.kept_before(), tried.kept()], [2, 1, 2]);
        assert_eq!(tried.why.as_deref(), Some("too small"));
        assert!(tried.is_late);
        assert_eq!(tried.choices, [choice(7)]);
        assert_eq!(tried.drawn, ["a: 1", "b: [2, 3]"]);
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
