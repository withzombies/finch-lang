//! One task-local raw DEFLATE member at a time. The same single-chunk input
//! and cleanup registry serve gzip streams. ZIP provides its own CRC and
//! expected size, and requires exact consumption of the compressed bytes.
use super::codec_input::{Feed, read_size};
use super::codec_stream::{Codec, insert, register, take};
use super::zip_step::advance;
use crate::batteries::input::buffer_export;
use crate::batteries::wire::{alloc_u8_array, wire_ok};
use crate::sched::native::on_worker;
use finch_abi::ObjHeader;
use flate2::{Decompress, FlushDecompress, Status};
use std::io::{self, BufRead};

pub(super) struct Decoder {
    feed: Feed,
    stream: Decompress,
    finished: bool,
}

impl Decoder {
    fn new() -> Self {
        Self {
            feed: Feed::default(),
            stream: Decompress::new(false),
            finished: false,
        }
    }

    /// A successful empty output marks the verified end of this member.
    /// WouldBlock asks Finch to supply the next bounded input chunk.
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        while !self.finished {
            let input = self.feed.fill_buf()?;
            let before = (self.stream.total_in(), self.stream.total_out());
            let status = self
                .stream
                .decompress(input, output, FlushDecompress::None)
                .map_err(|_| io::ErrorKind::InvalidData)?;
            let after = (self.stream.total_in(), self.stream.total_out());
            self.finished = status == Status::StreamEnd;
            let (used, emitted) = advance(input.len(), output.len(), before, after, self.finished)
                .ok_or(io::ErrorKind::InvalidData)?;
            self.feed.consume(used);
            if emitted != 0 {
                return Ok(emitted);
            }
        }
        Ok(0)
    }
}

buffer_export! { fn rt_zip_inflate_new() -> i64 => create; }
buffer_export! { fn rt_zip_inflate_feed(id: i64, chunk: bytes) -> i64 => feed; }
buffer_export! { fn rt_zip_inflate_read(id: i64, max: i64) -> *mut ObjHeader => decode; }

fn create() -> i64 {
    register(on_worker(|| Codec::Zip(Box::new(Decoder::new()))))
}

fn feed(id: i64, chunk: &[u8]) -> i64 {
    let Some(Codec::Zip(mut decoder)) = take(id) else {
        return 0;
    };
    if decoder.finished || !decoder.feed.offer(chunk) {
        return 0;
    }
    insert(id, Codec::Zip(decoder));
    1
}

// Tag 0 is terminal corruption. Tag 1 carries bytes or the verified EOF.
// Tag 2 requests input. No Finch pointers survive this call.
fn decode(id: i64, max: i64) -> *mut ObjHeader {
    let Some(size) = read_size(max) else {
        return alloc_u8_array(&[0]);
    };
    let Some(Codec::Zip(mut decoder)) = take(id) else {
        return alloc_u8_array(&[0]);
    };
    let mut output = vec![0; size];
    let result = match on_worker(|| decoder.read(&mut output)) {
        Ok(0) => return wire_ok(&[]),
        Ok(n) => wire_ok(&output[..n]),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => alloc_u8_array(&[2]),
        Err(_) => return alloc_u8_array(&[0]),
    };
    insert(id, Codec::Zip(decoder));
    result
}

buffer_export! { fn rt_zip_deflate_new() -> i64 => encoder_start; }
buffer_export! { fn rt_zip_deflate_write(id: i64, chunk: bytes) -> *mut ObjHeader => encode; }
buffer_export! { fn rt_zip_deflate_finish(id: i64) -> *mut ObjHeader => finish; }

fn encoder_start() -> i64 {
    register(on_worker(|| {
        Codec::Deflate(Box::new(flate2::write::DeflateEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        )))
    }))
}

fn encode(id: i64, chunk: &[u8]) -> *mut ObjHeader {
    use std::io::Write;
    let Some(Codec::Deflate(mut encoder)) = take(id) else {
        return alloc_u8_array(&[0]);
    };
    if chunk.len() > super::codec_input::WINDOW || on_worker(|| encoder.write_all(chunk)).is_err() {
        return alloc_u8_array(&[0]);
    }
    let result = wire_ok(encoder.get_ref());
    encoder.get_mut().clear();
    insert(id, Codec::Deflate(encoder));
    result
}

fn finish(id: i64) -> *mut ObjHeader {
    let Some(Codec::Deflate(encoder)) = take(id) else {
        return alloc_u8_array(&[0]);
    };
    match on_worker(|| encoder.finish()) {
        Ok(output) => wire_ok(&output),
        Err(_) => alloc_u8_array(&[0]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::DeflateEncoder};
    use std::io::Write;

    fn inflate(input: &[u8], step: usize, output_size: usize) -> io::Result<Vec<u8>> {
        let mut decoder = Decoder::new();
        let mut output = vec![0; output_size];
        let mut result = Vec::new();
        let mut chunks = input.chunks(step);
        loop {
            match decoder.read(&mut output) {
                Ok(0) => {
                    if chunks.next().is_some() {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    return Ok(result);
                }
                Ok(n) => result.extend_from_slice(&output[..n]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(decoder.feed.offer(chunks.next().unwrap_or_default()));
                }
                Err(error) => return Err(error),
            }
        }
    }

    #[test]
    fn raw_stream_checks_the_final_block_even_when_all_output_was_delivered() -> io::Result<()> {
        let raw = [75, 76, 74, 6, 0];
        for n in 1..=raw.len() {
            assert_eq!(inflate(&raw, n, 1)?, b"abc");
            assert!(inflate(&raw[..n - 1], 1, 1).is_err());
        }
        assert_eq!(inflate(&[3, 0], 1, 1)?, b"");
        assert!(inflate(&[3, 0, 1], 3, 1).is_err());
        assert!(inflate(&[3, 0, 1], 2, 1).is_err());
        assert!(inflate(&[0xff, 0], 2, 1).is_err());
        Ok(())
    }

    #[test]
    #[cfg(not(miri))]
    fn highly_compressible_entry_crosses_multiple_output_windows() -> io::Result<()> {
        let data = vec![0x7a; 200_000];
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&data)?;
        let raw = encoder.finish()?;
        assert_eq!(inflate(&raw, 7, 4095)?, data);
        assert_eq!(inflate(&raw, 65536, 65536)?, data);
        Ok(())
    }
}
