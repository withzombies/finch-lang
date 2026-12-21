//! A shared file position belongs to all aliases, including writers.
//! Inspect a block without consuming it, then advance only through LF.

use super::{
    DEFAULT_READER_BUF_CAP, File, FileInner, IoError, call_blocking_owned, check_file_deadline,
    checked_line_advance, map_blocking_err, read_at, seek_relative,
};
use std::sync::Arc;
use std::time::Instant;

enum LineStep {
    More(Vec<u8>),
    Done(Vec<u8>),
    Eof,
    Stream(Vec<u8>),
}

impl File {
    /// Reads a single `\n`-terminated UTF-8 line from the shared stream offset.
    ///
    /// Returns `Ok(None)` at EOF, or `Ok(Some(line))` (excluding the trailing `\n`).
    pub fn read_line(&self) -> Result<Option<String>, IoError> {
        let deadline = crate::scope::deadline::current();
        let mut bytes = Vec::new();
        loop {
            check_file_deadline(deadline)?;
            if self.is_closed() {
                return Err(IoError::Closed);
            }
            // One owned job per block bounds work after cancellation. It
            // takes no references to the task and parks with no locks held.
            let inner = Arc::clone(&self.inner);
            let step = call_blocking_owned(move || inner.line_step(bytes, deadline))
                .map_err(map_blocking_err)??;
            match step {
                LineStep::More(part) => bytes = part,
                LineStep::Eof => return Ok(None),
                LineStep::Done(line) => return decode(line),
                LineStep::Stream(part) => return self.read_stream_line(part),
            }
        }
    }

    fn read_stream_line(&self, mut bytes: Vec<u8>) -> Result<Option<String>, IoError> {
        let mut single = [0u8; 1];
        loop {
            if self.read(&mut single)? == 0 {
                if bytes.is_empty() {
                    return Ok(None);
                }
                break;
            }
            if single[0] == b'\n' {
                break;
            }
            bytes.push(single[0]);
        }
        decode(bytes)
    }
}

fn decode(bytes: Vec<u8>) -> Result<Option<String>, IoError> {
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| IoError::InvalidInput)
}

impl FileInner {
    fn line_step(
        &self,
        mut bytes: Vec<u8>,
        deadline: Option<Instant>,
    ) -> Result<LineStep, IoError> {
        let _stream = self.stream_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_closed() {
            return Err(IoError::Closed);
        }
        let guard = self.fd.read().unwrap_or_else(|e| e.into_inner());
        let fd = guard.ok_or(IoError::Closed)?;
        check_file_deadline(deadline)?;
        // Pipes and devices must never lose bytes after the delimiter.
        let Ok((libc::S_IFREG, offset)) = self.position(fd) else {
            return Ok(LineStep::Stream(bytes));
        };
        let mut block = [0; DEFAULT_READER_BUF_CAP];
        let n = match read_at(fd, &mut block, offset, deadline) {
            Err(IoError::Unsupported | IoError::InvalidInput) => {
                return Ok(LineStep::Stream(bytes));
            }
            other => other?,
        };
        if n == 0 {
            return Ok(if bytes.is_empty() {
                LineStep::Eof
            } else {
                LineStep::Done(bytes)
            });
        }
        let delimiter = block[..n].iter().position(|&byte| byte == b'\n');
        let consumed = delimiter.map_or(n, |i| i + 1);
        check_file_deadline(deadline)?;
        let (advance, next) = checked_line_advance(offset, consumed)?;
        if seek_relative(fd, advance)? != next {
            return Err(IoError::InvalidInput);
        }
        bytes.extend_from_slice(&block[..delimiter.unwrap_or(n)]);
        Ok(if delimiter.is_some() {
            LineStep::Done(bytes)
        } else {
            LineStep::More(bytes)
        })
    }
}

#[cfg(all(test, not(any(miri, kani))))]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn shared_line_consumes_only_through_lf_even_on_invalid_utf8() {
        let path = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(path.path(), b"\ncr\r\n\xff\na\nnext\ntail\r").unwrap();
        let file = File::open(path.path(), libc::O_RDWR, 0).unwrap();
        let alias = file.clone();
        assert_eq!(file.read_line().unwrap().as_deref(), Some(""));
        assert_eq!(alias.read_line().unwrap().as_deref(), Some("cr\r"));
        assert_eq!(file.read_line(), Err(IoError::InvalidInput));
        assert_eq!(alias.read_line().unwrap().as_deref(), Some("a"));
        file.write_all(b"N").unwrap();
        let mut rest = [0; 4];
        assert_eq!(alias.read(&mut rest), Ok(4));
        assert_eq!(&rest, b"ext\n");
        assert_eq!(file.read_line().unwrap().as_deref(), Some("tail\r"));
        assert_eq!(alias.read_line(), Ok(None));
        assert_eq!(file.read_line(), Ok(None));
        assert_eq!(
            std::fs::read(path.path()).unwrap(),
            b"\ncr\r\n\xff\na\nNext\ntail\r"
        );
        assert_eq!(file.inner.positional_probes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn shared_line_advances_by_block_and_stops_at_an_expired_deadline() {
        let path = tempfile::NamedTempFile::new().unwrap();
        let prefix = "x".repeat(DEFAULT_READER_BUF_CAP);
        let split = format!("{}🪶", &prefix[1..]);
        std::fs::write(path.path(), format!("{prefix}{split}\nend")).unwrap();
        let file = File::open(path.path(), libc::O_RDONLY, 0).unwrap();
        let LineStep::More(bytes) = file.inner.line_step(Vec::new(), None).unwrap() else {
            panic!("expected a full block before LF");
        };
        assert_eq!(bytes, prefix.as_bytes());
        assert!(matches!(
            file.inner.line_step(bytes, Some(Instant::now())),
            Err(IoError::TimedOut)
        ));
        assert_eq!(file.read_line().unwrap().as_deref(), Some(split.as_str()));
        assert_eq!(file.read_line().unwrap().as_deref(), Some("end"));
    }

    #[test]
    fn shared_line_handles_lf_on_either_side_of_a_block_boundary() {
        let path = tempfile::NamedTempFile::new().unwrap();
        let block = "x".repeat(DEFAULT_READER_BUF_CAP);
        let short = &block[1..];
        std::fs::write(path.path(), format!("{short}\n{block}\n{block}")).unwrap();
        let file = File::open(path.path(), libc::O_RDONLY, 0).unwrap();
        for expected in [short, &block, &block] {
            assert_eq!(file.read_line().unwrap().as_deref(), Some(expected));
        }
        assert_eq!(file.read_line(), Ok(None));
    }
}
