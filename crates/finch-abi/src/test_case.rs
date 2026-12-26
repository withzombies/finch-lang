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
    let kind = match kind {
        1 => RecordKind::Started,
        2 => RecordKind::Failed,
        3 => RecordKind::Skipped,
        4 => RecordKind::Stopped,
        _ => return None,
    };
    let len = usize::try_from(u32::from_le_bytes([a, b, c, d])).ok()?;
    let (text, rest) = rest.split_at_checked(len)?;
    Some((kind, text, rest))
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
    for damaged in [&log[..4], &log[..7], &[9, 0, 0, 0, 0], empty] {
        assert_eq!(split_record(damaged), None);
    }
}
