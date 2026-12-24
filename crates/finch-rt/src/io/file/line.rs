//! A shared file position belongs to all aliases, including writers.
//! A regular file moves it only past a whole line that the caller gets. A pipe
//! or a device keeps the start of a line in `unread` until its LF arrives.

use super::handoff::{self, Handoff};
use super::{
    DEFAULT_READER_BUF_CAP, File, IoError, MAX_LINE, check_file_deadline, checked_line_advance,
    read_at, read_stream, seek_relative,
};
use std::collections::VecDeque;
use std::os::fd::{AsRawFd, RawFd};
use std::time::Instant;

enum Found {
    Line(Option<Vec<u8>>),
    Stream,
}

impl File {
    /// Reads a single `\n`-terminated UTF-8 line from the shared stream offset.
    ///
    /// Returns `Ok(None)` at EOF, or `Ok(Some(line))` (excluding the trailing `\n`).
    /// After an interruption or `LimitExceeded` the next read starts with the
    /// same bytes.
    pub fn read_line(&self) -> Result<Option<String>, IoError> {
        let deadline = crate::scope::deadline::current();
        check_file_deadline(deadline)?;
        if self.is_closed() {
            return Err(IoError::Closed);
        }
        // The length limit bounds the work of a job after a cancellation. It
        // takes no references to the task and parks with no locks held.
        let file = self.clone();
        let found = handoff::call(move |handoff| file.regular_line(handoff, deadline))?;
        let line = match found {
            Found::Line(line) => line,
            Found::Stream => self.stream_line(deadline)?,
        };
        line.map(|bytes| String::from_utf8(bytes).map_err(|_| IoError::InvalidInput))
            .transpose()
    }

    fn regular_line(
        &self,
        handoff: &Handoff<Found>,
        deadline: Option<Instant>,
    ) -> Result<(), IoError> {
        let lease = self.wait_for_stream()?;
        let fd = lease.as_raw_fd();
        check_file_deadline(deadline)?;
        // Pipes and devices must never lose bytes after the delimiter.
        let Ok((libc::S_IFREG, offset)) = self.inner.position(fd) else {
            handoff.deliver(|| Ok(Found::Stream));
            return Ok(());
        };
        let (line, consumed) = match find_line(fd, offset, deadline) {
            Err(IoError::Unsupported | IoError::InvalidInput) => {
                handoff.deliver(|| Ok(Found::Stream));
                return Ok(());
            }
            other => other?,
        };
        handoff.deliver(|| {
            if consumed > 0 {
                let (advance, next) = checked_line_advance(offset, consumed)?;
                if seek_relative(fd, advance)? != next {
                    return Err(IoError::InvalidInput);
                }
            }
            Ok(Found::Line(line))
        });
        Ok(())
    }

    fn stream_line(&self, deadline: Option<Instant>) -> Result<Option<Vec<u8>>, IoError> {
        #[cfg(all(target_os = "linux", not(any(miri, kani))))]
        if let Some(rt) = super::active_runtime_inner()
            && super::current_task().is_some()
            && rt.poller.is_io_uring_active()
            // Hold the position for the whole line, also while the task waits.
            && let Some(_lease) = self.try_stream()?
        {
            let result = self.fill_line(|| {
                let mut byte = [0];
                rt.poller
                    .read_lease(self.independent()?, &mut byte, u64::MAX)
                    .map(|n| (n > 0).then_some(byte[0]))
                    .map_err(super::map_std_io_err)
            });
            match result {
                Ok(()) => return Ok(take_line(&mut self.inner.unread())),
                // This kernel has no such read. Continue on a thread.
                Err(IoError::Os(libc::ENOSYS)) => {}
                Err(error) => return Err(error),
            }
        }
        let file = self.clone();
        handoff::call(move |handoff| {
            let lease = file.wait_for_stream()?;
            file.fill_line(|| {
                if !handoff.is_awaited() {
                    return Err(IoError::Cancelled);
                }
                let mut byte = [0];
                let n = read_stream(lease.as_raw_fd(), &mut byte, deadline)?;
                Ok((n > 0).then_some(byte[0]))
            })?;
            handoff.deliver(|| Ok(take_line(&mut file.inner.unread())));
            Ok(())
        })
    }

    /// Add to `unread` until it has a whole line or the input ends. The caller
    /// holds the stream lease, so no other reader comes between two bytes.
    fn fill_line(
        &self,
        mut next: impl FnMut() -> Result<Option<u8>, IoError>,
    ) -> Result<(), IoError> {
        let lf = |held: &VecDeque<u8>| held.iter().take(MAX_LINE + 1).any(|&b| b == b'\n');
        if lf(&self.inner.unread()) {
            return Ok(());
        }
        loop {
            if self.inner.unread().len() > MAX_LINE {
                return Err(IoError::LimitExceeded);
            }
            let Some(byte) = next()? else {
                return Ok(());
            };
            self.inner.unread().push_back(byte);
            if byte == b'\n' {
                return Ok(());
            }
        }
    }
}

/// The first line without its LF, or everything at the end of the input.
fn take_line(held: &mut VecDeque<u8>) -> Option<Vec<u8>> {
    if held.is_empty() {
        return None;
    }
    let end = held.iter().position(|&b| b == b'\n');
    let line = held.drain(..end.unwrap_or(held.len())).collect();
    held.pop_front();
    if held.is_empty() {
        *held = VecDeque::new();
    }
    Some(line)
}

/// Look for a line at `offset` without a change of the position. Also returns
/// how far the line and its LF reach.
fn find_line(
    fd: RawFd,
    offset: libc::off_t,
    deadline: Option<Instant>,
) -> Result<(Option<Vec<u8>>, usize), IoError> {
    let mut line = Vec::new();
    let mut block = [0; DEFAULT_READER_BUF_CAP];
    let mut at = offset;
    loop {
        let n = read_at(fd, &mut block, at, deadline)?;
        if n == 0 {
            let consumed = line.len();
            return Ok(((consumed > 0).then_some(line), consumed));
        }
        let end = block[..n].iter().position(|&byte| byte == b'\n');
        line.extend_from_slice(&block[..end.unwrap_or(n)]);
        if line.len() > MAX_LINE {
            return Err(IoError::LimitExceeded);
        }
        if end.is_some() {
            let consumed = line.len() + 1;
            return Ok((Some(line), consumed));
        }
        at = checked_line_advance(at, n)?.1;
    }
}

#[cfg(all(test, not(any(miri, kani))))]
mod tests {
    use super::*;
    use std::os::fd::IntoRawFd;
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
    fn a_line_without_a_reader_leaves_the_position_at_its_start() {
        let path = tempfile::NamedTempFile::new().unwrap();
        let line = format!("{}🪶", "x".repeat(2 * DEFAULT_READER_BUF_CAP - 1));
        std::fs::write(path.path(), format!("{line}\nend")).unwrap();
        let file = File::open(path.path(), libc::O_RDONLY, 0).unwrap();
        let expired = Some(Instant::now());
        let late = handoff::call({
            let file = file.clone();
            move |handoff| file.regular_line(handoff, expired)
        });
        assert!(matches!(late, Err(IoError::TimedOut)));
        let given_up = handoff::call({
            let file = file.clone();
            move |handoff| {
                handoff.leave();
                file.regular_line(handoff, None)
            }
        });
        assert!(matches!(given_up, Err(IoError::Cancelled)));
        assert_eq!(file.read_line().unwrap().as_deref(), Some(line.as_str()));
        assert_eq!(file.read_line().unwrap().as_deref(), Some("end"));
    }

    #[test]
    fn a_line_has_a_limit_in_files_readers_and_pipes() {
        let path = tempfile::NamedTempFile::new().unwrap();
        let full = "x".repeat(MAX_LINE);
        std::fs::write(path.path(), format!("{full}\n{full}\r\nend\n")).unwrap();
        let file = File::open(path.path(), libc::O_RDONLY, 0).unwrap();
        let mut reader = file.reader().unwrap();
        assert_eq!(file.read_line().unwrap().as_deref(), Some(full.as_str()));
        assert_eq!(reader.read_line().unwrap().as_deref(), Some(full.as_str()));
        for _ in 0..2 {
            assert_eq!(file.read_line(), Err(IoError::LimitExceeded));
            assert_eq!(reader.read_line(), Err(IoError::LimitExceeded));
        }
        let mut rest = vec![0; MAX_LINE + 2];
        for part in rest.chunks_mut(64 * 1024) {
            assert_eq!(file.read(part), Ok(part.len()));
        }
        assert!(rest.ends_with(b"x\r\n"));
        assert_eq!(file.read_line().unwrap().as_deref(), Some("end"));

        let (read, write) = std::io::pipe().unwrap();
        // SAFETY: Each descriptor comes from its only owner.
        // KANI: proof_io_file_close
        let (read, write) = unsafe {
            (
                File::from_raw_fd(read.into_raw_fd()),
                File::from_raw_fd(write.into_raw_fd()),
            )
        };
        let sender = std::thread::spawn(move || {
            write
                .write_all("x".repeat(MAX_LINE + 1).as_bytes())
                .unwrap();
            write.write_all(b"y\nend").unwrap();
        });
        assert_eq!(read.read_line(), Err(IoError::LimitExceeded));
        assert_eq!(read.read_line(), Err(IoError::LimitExceeded));
        let mut all = vec![0; MAX_LINE + 1];
        assert_eq!(read.read(&mut all), Ok(MAX_LINE + 1));
        assert_eq!(read.read_line().unwrap().as_deref(), Some("y"));
        assert_eq!(read.read_line().unwrap().as_deref(), Some("end"));
        assert_eq!(read.read_line(), Ok(None));
        sender.join().unwrap();
    }

    #[test]
    fn a_pipe_keeps_the_start_of_a_line_and_a_late_byte() {
        let (read, write) = std::io::pipe().unwrap();
        // SAFETY: Each descriptor comes from its only owner.
        // KANI: proof_io_file_close
        let (read, write) = unsafe {
            (
                File::from_raw_fd(read.into_raw_fd()),
                File::from_raw_fd(write.into_raw_fd()),
            )
        };
        write.write_all(b"ab").unwrap();
        let mut left = 3;
        let stopped = read.fill_line(|| {
            left -= 1;
            if left == 0 {
                return Err(IoError::Cancelled);
            }
            let mut byte = [0];
            read_stream(read.inner.raw, &mut byte, None).map(|_| Some(byte[0]))
        });
        assert_eq!(stopped, Err(IoError::Cancelled));
        read.inner.give_back(read.inner.raw, b"c\nd");
        assert_eq!(read.read_line().unwrap().as_deref(), Some("abc"));
        let mut one = [0; 8];
        assert_eq!(read.read(&mut one), Ok(1));
        assert_eq!(one[0], b'd');
        write.write_all(b"e\n").unwrap();
        assert_eq!(read.read_line().unwrap().as_deref(), Some("e"));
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
