//! A read turn is exclusive across aliases. Peek before consuming a line
//! so the following bytes stay in the socket, even for a raw byte reader.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::MutexGuard;
use std::sync::atomic::Ordering;

use super::{IoError, PollDirection, Socket, acquire_direction_turn, native};

pub(crate) const READ_SCRATCH: usize = 4096;
const MAX_READ_CHUNK: usize = 64 * 1024;
/// The longest line of a socket or a file, without its ending. The same as in
/// `BufferedByteReader.readLine`.
pub(crate) const MAX_LINE: usize = 1 << 20;

/// A read returns up to the requested amount. A caller's limit is not
/// a request to allocate that much memory before seeing any data.
pub(crate) fn chunk_len(limit: usize) -> usize {
    limit.min(MAX_READ_CHUNK)
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Peek,
    Consume,
}

impl Socket {
    pub(super) fn unfinished(&self) -> MutexGuard<'_, VecDeque<u8>> {
        self.inner
            .unfinished
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Read up to `buf.len()` bytes cooperatively in one read turn.
    pub fn read(&self, buf: &mut [u8]) -> Result<usize, IoError> {
        if buf.is_empty() {
            return if self.inner.closed.load(Ordering::Acquire) {
                Err(IoError::Closed)
            } else {
                Ok(0)
            };
        }
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = acquire_direction_turn(&self.inner.read_dir, cb)?;
        match take_first(&mut self.unfinished(), buf) {
            0 => {}
            n => return Ok(n),
        }
        self.receive(buf, Mode::Consume)
    }

    /// Read one byte, returning `IoError::Closed` at EOF.
    pub fn read_byte(&self) -> Result<u8, IoError> {
        let mut byte = [0u8; 1];
        match self.read(&mut byte)? {
            0 => Err(IoError::Closed),
            _ => Ok(byte[0]),
        }
    }

    /// Read a line of up to `MAX_LINE` bytes of text. If this fails before the
    /// end of the line, every byte stays for the next read of any kind.
    pub(crate) fn read_line<'a>(
        &self,
        scratch: &'a mut [u8; READ_SCRATCH],
    ) -> Result<Cow<'a, str>, IoError> {
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = acquire_direction_turn(&self.inner.read_dir, cb)?;
        read_line_with(
            scratch,
            || self.unfinished(),
            |buf, mode| self.receive(buf, mode),
        )
    }

    // The caller owns the read turn. Only the descriptor guard spans the
    // actual nonblocking call. The task may park between attempts.
    fn receive(&self, buf: &mut [u8], mode: Mode) -> Result<usize, IoError> {
        self.inner
            .wait_for_readiness(PollDirection::Read, None, |socket| {
                native::receive(socket, buf, mode == Mode::Peek)
            })
    }
}

/// Move as many held bytes as fit, and give the memory back after the last.
pub(crate) fn take_first(held: &mut VecDeque<u8>, buf: &mut [u8]) -> usize {
    let n = held.len().min(buf.len());
    for (to, from) in buf.iter_mut().zip(held.drain(..n)) {
        *to = from;
    }
    if held.is_empty() {
        *held = VecDeque::new();
    }
    n
}

/// Include the first LF but leave every byte after it for the next read.
pub(crate) fn line_prefix(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |i| i + 1)
}

/// `held` is the start of this line from an earlier call. It never has an LF,
/// and at most one byte more than the limit, which must then be a CR.
fn read_line_with<'a, 'h>(
    scratch: &'a mut [u8; READ_SCRATCH],
    held: impl Fn() -> MutexGuard<'h, VecDeque<u8>>,
    mut receive: impl FnMut(&mut [u8], Mode) -> Result<usize, IoError>,
) -> Result<Cow<'a, str>, IoError> {
    let end = loop {
        // Look at the next bytes first, and take only what fits.
        let (start, ends_in_cr) = {
            let held = held();
            (held.len(), held.back() == Some(&b'\r'))
        };
        if start > MAX_LINE && !ends_in_cr {
            return Err(IoError::LimitExceeded);
        }
        let seen = match receive(scratch, Mode::Peek) {
            Ok(0) if start > MAX_LINE => return Err(IoError::LimitExceeded),
            Ok(0) if start > 0 => break None,
            Ok(0) => return Err(IoError::Closed),
            Ok(n) => &scratch[..n],
            Err(err) => return Err(err),
        };
        let mut count = line_prefix(seen);
        if let Some(text) = seen[..count].strip_suffix(b"\n") {
            let has_cr = text.last().map_or(ends_in_cr, |&b| b == b'\r');
            if start + text.len() - usize::from(has_cr) > MAX_LINE {
                return Err(IoError::LimitExceeded);
            }
        } else {
            count = count.min(MAX_LINE + 1 - start);
            if count == 0 {
                return Err(IoError::LimitExceeded);
            }
        }
        // The actual read can be shorter than the peek. Validate UTF-8
        // only once the full line is available, including split scalars.
        let n = match receive(&mut scratch[..count], Mode::Consume)? {
            0 => continue,
            n => n,
        };
        let part = &scratch[..n];
        if let Some(last) = part.strip_suffix(b"\n") {
            break Some(last.len());
        }
        held().extend(part);
    };
    let mut line = Vec::from(std::mem::take(&mut *held()));
    if let Some(n) = end {
        let last = &scratch[..n];
        if line.is_empty() {
            return std::str::from_utf8(last.strip_suffix(b"\r").unwrap_or(last))
                .map(Cow::Borrowed)
                .map_err(|_| IoError::InvalidInput);
        }
        line.extend_from_slice(last);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    String::from_utf8(line)
        .map(Cow::Owned)
        .map_err(|_| IoError::InvalidInput)
}
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Model nonblocking recv after readiness, including short consumption
    // even when the earlier peek saw a complete line.
    fn next<'a>(
        scratch: &'a mut [u8; READ_SCRATCH],
        held: &Mutex<VecDeque<u8>>,
        stream: &mut &[u8],
        max_consume: usize,
    ) -> (Result<Cow<'a, str>, IoError>, usize) {
        let mut calls = 0;
        let line = read_line_with(
            scratch,
            || held.lock().unwrap(),
            |dest, mode| {
                calls += 1;
                let available = stream.len().min(dest.len());
                let n = match mode {
                    Mode::Peek => available,
                    Mode::Consume => available.min(max_consume),
                };
                dest[..n].copy_from_slice(&stream[..n]);
                if mode == Mode::Consume {
                    *stream = &stream[n..];
                }
                Ok(n)
            },
        );
        (line, calls)
    }

    #[test]
    fn one_ready_line_uses_two_receives_and_leaves_the_rest_in_the_socket() {
        let held = Mutex::default();
        let mut buf = [0; READ_SCRATCH];
        let wire = format!("{}\r\nNEXT", "a".repeat(3000));
        let mut input = wire.as_bytes();
        let (line, calls) = next(&mut buf, &held, &mut input, usize::MAX);
        assert!(matches!(line, Ok(Cow::Borrowed(text)) if text.len() == 3000));
        assert_eq!(calls, 2);
        assert_eq!(input, b"NEXT");
        assert_eq!(chunk_len(usize::MAX), MAX_READ_CHUNK);
    }

    #[test]
    fn partial_reads_reassemble_utf8_and_leave_the_next_record_alone() {
        let held = Mutex::default();
        for cap in [1, 2, 3, 4, 32, READ_SCRATCH] {
            let mut buf = [0; READ_SCRATCH];
            let mut input = "é中☘️\r\n\ntrailing\r".as_bytes();
            for expected in ["é中☘️", "", "trailing\r"] {
                let (line, _) = next(&mut buf, &held, &mut input, cap);
                assert_eq!(line.as_deref(), Ok(expected));
            }
            assert_eq!(
                next(&mut buf, &held, &mut input, cap).0,
                Err(IoError::Closed)
            );
        }
        let mut buf = [0; READ_SCRATCH];
        let mut input = b"\xFF\nintact".as_slice();
        assert_eq!(
            next(&mut buf, &held, &mut input, 1).0,
            Err(IoError::InvalidInput)
        );
        assert_eq!(input, b"intact");
    }

    #[test]
    fn an_interrupted_line_goes_on_in_the_next_call_or_the_next_read() {
        let held = Mutex::default();
        let mut buf = [0; READ_SCRATCH];
        for error in [IoError::Cancelled, IoError::TimedOut, IoError::BrokenPipe] {
            let mut step = 0;
            let result = read_line_with(
                &mut buf,
                || held.lock().unwrap(),
                |dest, _| {
                    step += 1;
                    if step > 2 {
                        return Err(error);
                    }
                    dest[..3].copy_from_slice(b"abc");
                    Ok(3)
                },
            );
            assert_eq!(result, Err(error));
        }
        let mut two = [0; 2];
        assert_eq!(take_first(&mut held.lock().unwrap(), &mut two), 2);
        assert_eq!(&two, b"ab");
        let mut input = b"def\nnext".as_slice();
        let (line, _) = next(&mut buf, &held, &mut input, usize::MAX);
        assert_eq!(line.as_deref(), Ok("cabcabcdef"));
        assert_eq!(input, b"next");
        assert_eq!(held.lock().unwrap().capacity(), 0);
    }

    #[test]
    fn a_line_has_a_limit_and_a_longer_one_stays_readable() {
        let full = "x".repeat(MAX_LINE);
        for cap in [1000, usize::MAX] {
            for (ending, fits) in [
                ("\n", true),
                ("\r\n", true),
                ("", true),
                ("x\n", false),
                ("\r", false),
                ("\rx\n", false),
                ("xxxx", false),
                ("x\r\n", false),
            ] {
                let held = Mutex::default();
                let mut buf = [0; READ_SCRATCH];
                let wire = format!("{full}{ending}");
                let mut input = wire.as_bytes();
                let (line, _) = next(&mut buf, &held, &mut input, cap);
                if fits {
                    assert_eq!(line.as_deref(), Ok(full.as_str()), "{ending:?}");
                    continue;
                }
                assert_eq!(line, Err(IoError::LimitExceeded), "{ending:?}");
                let (again, _) = next(&mut buf, &held, &mut input, cap);
                assert_eq!(again, Err(IoError::LimitExceeded));
                let mut held = held.into_inner().unwrap();
                assert!(held.len() <= MAX_LINE + 1);
                assert_eq!(held.len() + input.len(), wire.len(), "nothing is lost");
                let mut all = vec![0; held.len()];
                assert_eq!(take_first(&mut held, &mut all), all.len());
                assert!(all.iter().all(|&b| b == b'x' || b == b'\r'));
            }
        }
    }
}
