//! What a generated test program and its runtime tell each other about a case.

/// The answer of `rt_test_case_end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum Verdict {
    Passed = 0,
    Failed = 1,
    /// Something outside of the case cancelled the whole program.
    Interrupted = 2,
    /// It said why it could not run.
    Skipped = 3,
    /// This was one try of a test that draws values, and there is another one.
    Again = 4,
}

/// What the program writes to the file that its runner names in
/// [`crate::symbols::TEST_CASE_PROGRESS_ENV`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RecordKind {
    /// The number of the case that starts now, as eight little-endian bytes.
    /// One past the last case tells that all of them returned.
    Started = 1,
    /// The text of one failure.
    Failed = 2,
    /// The reason of a skipped case.
    Skipped = 3,
    /// Why the process stopped, if a trap could say so.
    Stopped = 4,
    /// The case reached its limit. The text of the failure comes on its own.
    Late = 5,
    /// The position in the plan of the try that starts now, as eight
    /// little-endian bytes.
    Try = 6,
    /// The reason why the test left out the current try.
    LeftOut = 7,
    /// The next [`crate::draws::Choice`] of the current try.
    Choice = 8,
    /// `file:line: value` of something that the current try drew. A count comes
    /// first, as eight little-endian bytes: this text takes the place of all
    /// earlier ones but the first `count`.
    Drawn = 9,
    /// What the test met at a change that is not in use, as
    /// [`crate::changes::change_record`] writes it.
    Change = 10,
    /// What the process has [`crate::changes::Used`] so far. Only the last one
    /// counts.
    Used = 11,
    /// The test came to a place of its package for the first time, as
    /// [`reached_record`] writes it.
    Reached = 12,
}

impl RecordKind {
    const ALL: [Self; 12] = [
        Self::Started,
        Self::Failed,
        Self::Skipped,
        Self::Stopped,
        Self::Late,
        Self::Try,
        Self::LeftOut,
        Self::Choice,
        Self::Drawn,
        Self::Change,
        Self::Used,
        Self::Reached,
    ];
}

/// The text of a [`RecordKind::Reached`]: the number of the place.
pub const fn reached_record(place: u32) -> [u8; 4] {
    place.to_le_bytes()
}

pub fn read_reached_record(record: &[u8]) -> Option<u32> {
    record.try_into().ok().map(u32::from_le_bytes)
}

/// The limit of a test for a message, such as `5 minutes`.
pub fn limit_text(limit_ms: u64) -> String {
    let units = [(3_600_000, "hour"), (60_000, "minute"), (1000, "second")];
    let unit = units
        .into_iter()
        .find(|(unit, _)| limit_ms.is_multiple_of(*unit));
    let (unit, name) = unit.unwrap_or((1, "millisecond"));
    let count = limit_ms / unit;
    format!("{count} {name}{}", if count == 1 { "" } else { "s" })
}

/// The kind and the length of the text that follows.
pub const RECORD_HEADER: usize = 5;

pub const fn record_header(kind: RecordKind, len: u32) -> [u8; RECORD_HEADER] {
    let [a, b, c, d] = len.to_le_bytes();
    [kind as u8, a, b, c, d]
}

/// Read the first record. `None` means that `log` is damaged or empty.
pub fn split_record(log: &[u8]) -> Option<(RecordKind, &[u8], &[u8])> {
    let (&[kind, a, b, c, d], rest) = log.split_first_chunk::<RECORD_HEADER>()?;
    let kind = RecordKind::ALL.into_iter().find(|k| *k as u8 == kind)?;
    let len = usize::try_from(u32::from_le_bytes([a, b, c, d])).ok()?;
    let (text, rest) = rest.split_at_checked(len)?;
    Some((kind, text, rest))
}

#[test]
fn a_limit_is_shown_in_its_largest_whole_unit() {
    for (limit, text) in [
        (3_600_000, "1 hour"),
        (300_000, "5 minutes"),
        (90_000, "90 seconds"),
        (1500, "1500 milliseconds"),
    ] {
        assert_eq!(limit_text(limit), text);
    }
}

#[test]
fn records_read_back_and_damage_is_noticed() {
    let mut log = record_header(RecordKind::Failed, 3).to_vec();
    log.extend(b"why");
    log.extend(record_header(RecordKind::Skipped, 0));
    let (kind, text, rest) = split_record(&log).unwrap();
    assert_eq!((kind, text), (RecordKind::Failed, &b"why"[..]));
    let empty = &b""[..];
    assert_eq!(
        split_record(rest),
        Some((RecordKind::Skipped, empty, empty))
    );
    for damaged in [&log[..4], &log[..7], &[13, 0, 0, 0, 0], empty] {
        assert_eq!(split_record(damaged), None);
    }
}
