//! One compressed input chunk shared by the push adapter and the pull decoder.
//! Empty input from the caller signals EOF. An exhausted chunk without EOF
//! asks the caller for more data without discarding partial parser state.
use std::io::{self, BufRead, Read};

pub(crate) const WINDOW: usize = 64 * 1024;

#[derive(Default)]
pub(crate) struct Feed {
    bytes: Vec<u8>,
    offset: usize,
    eof: bool,
}

impl Feed {
    pub(crate) fn offer(&mut self, input: &[u8]) -> bool {
        if self.eof || self.offset != self.bytes.len() || input.len() > WINDOW {
            return false;
        }
        self.bytes.clear();
        self.bytes.extend_from_slice(input);
        self.offset = 0;
        self.eof = input.is_empty();
        true
    }
}

impl BufRead for Feed {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.offset == self.bytes.len() && !self.eof {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(&self.bytes[self.offset..])
    }

    fn consume(&mut self, consumed: usize) {
        self.offset = self.offset.saturating_add(consumed).min(self.bytes.len());
    }
}

impl Read for Feed {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let n = self.fill_buf()?.read(output)?;
        self.consume(n);
        Ok(n)
    }
}

pub(crate) fn read_size(max: i64) -> Option<usize> {
    usize::try_from(max)
        .ok()
        .filter(|n| *n > 0)
        .map(|n| n.min(WINDOW))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_bounded_input_at_a_time_until_sticky_eof() {
        let mut feed = Feed::default();
        let mut scratch = [0u8; 2];
        assert_eq!(
            feed.read(&mut scratch).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(feed.offer(&[1, 2, 3]));
        assert_eq!(feed.read(&mut scratch).unwrap(), 2);
        assert_eq!(scratch, [1, 2]);
        assert!(!feed.offer(&[]));
        assert_eq!(feed.read(&mut scratch).unwrap(), 1);
        assert_eq!(scratch[0], 3);
        assert!(!feed.offer(&vec![0; WINDOW + 1]));
        assert!(feed.offer(&[]));
        assert!(!feed.offer(&[4]));
        assert_eq!(feed.read(&mut scratch).unwrap(), 0);
        assert_eq!(read_size(0), None);
        assert_eq!(read_size(i64::MIN), None);
        assert_eq!(read_size(i64::MAX), Some(WINDOW));
    }
}
