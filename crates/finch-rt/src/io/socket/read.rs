//! A read turn is exclusive across aliases. Peek before consuming a line
//! so the following bytes stay in the socket, even for a raw byte reader.

use std::borrow::Cow;
use std::sync::atomic::Ordering;

use super::{IoError, PollDirection, Socket, acquire_direction_turn, last_errno};

pub(crate) const READ_SCRATCH: usize = 4096;
const MAX_READ_CHUNK: usize = 64 * 1024;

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

    pub(crate) fn read_line<'a>(
        &self,
        scratch: &'a mut [u8; READ_SCRATCH],
    ) -> Result<Cow<'a, str>, IoError> {
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = acquire_direction_turn(&self.inner.read_dir, cb)?;
        read_line_with(scratch, |buf, mode| self.receive(buf, mode))
    }

    // The caller owns the read turn. Only the descriptor guard spans the
    // actual nonblocking call. The task may park between attempts.
    fn receive(&self, buf: &mut [u8], mode: Mode) -> Result<usize, IoError> {
        let flags = if mode == Mode::Peek {
            libc::MSG_PEEK
        } else {
            0
        };
        self.inner
            .wait_for_readiness(PollDirection::Read, None, |&fd| {
                loop {
                    // SAFETY: The live fd is protected by the read lock and
                    // recv writes at most buf.len() bytes before it returns.
                    // KANI: proof_socket_c_abi_handle_and_slice_guards
                    let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), flags) };
                    if n >= 0 {
                        return Ok(n as usize);
                    }
                    let err = last_errno();
                    if err != libc::EINTR {
                        return Err(IoError::from_errno(err));
                    }
                }
            })
    }
}

/// Include the first LF but leave every byte after it for the next read.
pub(crate) fn line_prefix(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |i| i + 1)
}

fn read_line_with(
    scratch: &mut [u8; READ_SCRATCH],
    mut receive: impl FnMut(&mut [u8], Mode) -> Result<usize, IoError>,
) -> Result<Cow<'_, str>, IoError> {
    let mut line = Vec::new();
    let end = loop {
        let chunk = receive(scratch, Mode::Peek).and_then(|n| {
            if n == 0 {
                return Ok(0);
            }
            let count = line_prefix(&scratch[..n]);
            receive(&mut scratch[..count], Mode::Consume)
        });
        let n = match chunk {
            Ok(0) | Err(IoError::Closed) if !line.is_empty() => break None,
            Ok(0) => return Err(IoError::Closed),
            Ok(n) => n,
            Err(err) => return Err(err),
        };
        // The actual read can be shorter than the peek. Validate UTF-8
        // only once the full line is available, including split scalars.
        let part = &scratch[..n];
        if let Some(last) = part.strip_suffix(b"\n") {
            break Some(last.len());
        }
        line.extend_from_slice(part);
    };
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
mod tests {
    use super::*;

    // Model nonblocking recv after readiness, including short consumption
    // even when the earlier peek saw a complete line.
    fn next<'a>(
        scratch: &'a mut [u8; READ_SCRATCH],
        stream: &mut &[u8],
        max_consume: usize,
    ) -> (Result<Cow<'a, str>, IoError>, usize) {
        let mut calls = 0;
        let line = read_line_with(scratch, |dest, mode| {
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
        });
        (line, calls)
    }

    #[test]
    fn one_ready_line_uses_two_receives_and_leaves_the_rest_in_the_socket() {
        let mut buf = [0; READ_SCRATCH];
        let wire = format!("{}\r\nNEXT", "a".repeat(3000));
        let mut input = wire.as_bytes();
        let (line, calls) = next(&mut buf, &mut input, usize::MAX);
        assert!(matches!(line, Ok(Cow::Borrowed(text)) if text.len() == 3000));
        assert_eq!(calls, 2);
        assert_eq!(input, b"NEXT");
        assert_eq!(chunk_len(usize::MAX), MAX_READ_CHUNK);
    }

    #[test]
    fn partial_reads_reassemble_utf8_and_leave_the_next_record_alone() {
        for cap in [1, 2, 3, 4, 32, READ_SCRATCH] {
            let mut buf = [0; READ_SCRATCH];
            let mut input = "é中☘️\r\n\ntrailing\r".as_bytes();
            for expected in ["é中☘️", "", "trailing\r"] {
                let (line, _) = next(&mut buf, &mut input, cap);
                assert_eq!(line.as_deref(), Ok(expected));
            }
            assert_eq!(next(&mut buf, &mut input, cap).0, Err(IoError::Closed));
        }
        let mut buf = [0; READ_SCRATCH];
        let mut input = b"\xFF\nintact".as_slice();
        assert_eq!(next(&mut buf, &mut input, 1).0, Err(IoError::InvalidInput));
        assert_eq!(input, b"intact");
    }

    #[test]
    fn cancellation_during_partial_line_is_not_reported_as_eof() {
        let mut buf = [0; READ_SCRATCH];
        let mut step = 0;
        let result = read_line_with(&mut buf, |dest, _| {
            step += 1;
            if step > 2 {
                return Err(IoError::Cancelled);
            }
            dest[..3].copy_from_slice(b"abc");
            Ok(3)
        });
        assert_eq!(result, Err(IoError::Cancelled));
    }
}
