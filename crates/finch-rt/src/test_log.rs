//! What a test program tells its runner besides its output: which case has
//! started, what failed and why the process stopped. The format is in
//! [`finch_abi::test_case`].

use std::fs::File;
use std::io::{self, Write as _};
use std::sync::OnceLock;

use finch_abi::test_case::{RECORD_HEADER, RecordKind, reached_record, record_header};

/// Kept open across worker migrations. A direct, unbuffered write stays
/// visible to the runner even if the program aborts.
static LOG: OnceLock<io::Result<Option<File>>> = OnceLock::new();

/// Record the case about to start, or one past the end after the last
/// successful return. A failed write tells the generated harness to stop
/// before running the case. Without a log nobody asked for one.
#[unsafe(no_mangle)]
pub extern "C" fn rt_test_case_progress(index: i64) -> bool {
    let log = LOG.get_or_init(|| {
        std::env::var_os(finch_abi::symbols::TEST_CASE_PROGRESS_ENV)
            .map(|path| File::options().append(true).open(path))
            .transpose()
    });
    let written = match log {
        Ok(None) => Ok(()),
        Ok(Some(file)) => append(file, RecordKind::Started, &index.to_le_bytes()),
        Err(error) => Err(error.kind().into()),
    };
    if let Err(reason) = written {
        let _ = writeln!(io::stderr(), "could not record test progress: {reason}");
        return false;
    }
    true
}

/// Tell the runner about the running case. A program without one has no log.
pub(crate) fn record(kind: RecordKind, text: &str) {
    record_bytes(kind, text.as_bytes());
}

pub(crate) fn record_bytes(kind: RecordKind, bytes: &[u8]) {
    if let Some(Ok(Some(file))) = LOG.get() {
        let _ = append(file, kind, bytes);
    }
}

/// A test came to a place of its package. Only a program for
/// `finch test --coverage` calls this, and rarely twice for one place.
#[unsafe(no_mangle)]
pub extern "C" fn rt_test_reached(place: i64) {
    if let Ok(place) = u32::try_from(place) {
        record_bytes(RecordKind::Reached, &reached_record(place));
    }
}

/// One write for a whole record, so that two tasks cannot mix theirs.
fn append(mut file: &File, kind: RecordKind, text: &[u8]) -> io::Result<()> {
    let len = u32::try_from(text.len()).map_err(io::Error::other)?;
    let mut record = Vec::with_capacity(RECORD_HEADER + text.len());
    record.extend(record_header(kind, len));
    record.extend(text);
    file.write_all(&record)
}

/// [`record`] for a signal handler: no allocation and no lock.
pub(crate) fn record_stop(text: &[u8]) {
    const LIMIT: usize = 1024;
    let Some(Ok(Some(file))) = LOG.get() else {
        return;
    };
    let mut file = file;
    let mut record = [0; RECORD_HEADER + LIMIT];
    let text = text.get(..LIMIT).unwrap_or(text);
    let Ok(len) = u32::try_from(text.len()) else {
        return;
    };
    let bytes = record_header(RecordKind::Stopped, len);
    let filled = bytes.iter().chain(text);
    for (slot, byte) in record.iter_mut().zip(filled) {
        *slot = *byte;
    }
    let _ = file.write_all(record.get(..RECORD_HEADER + text.len()).unwrap_or_default());
}
