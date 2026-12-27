//! Incremental codec state never retains an input slice or a Finch object.
//! The lock protects only handle lookup and replacement. The task-local
//! owner checks out its state across computation, without holding a lock
//! during compression or a callback into a reader or writer.
use super::codec_input::{Feed, WINDOW, read_size};
use super::input::{NewBytes, buffer_export};
use super::registry::Registry;
use super::wire::{U8ArrayBuilder, WIRE_OK, alloc_u8_array, try_alloc_u8_array_truncating};
use crate::sched::native::on_worker;
use finch_abi::ObjHeader;
use flate2::{Compression, bufread::MultiGzDecoder, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};

pub(super) enum Codec {
    Zip(Box<super::zip_stream::Decoder>),
    Deflate(Box<flate2::write::DeflateEncoder<U8ArrayBuilder>>),
    Hash(Sha256),
    Encode(Box<GzEncoder<U8ArrayBuilder>>),
    Decode(Box<MultiGzDecoder<Feed>>),
}

pub(super) fn wire_ok_builder() -> U8ArrayBuilder {
    let mut b = U8ArrayBuilder::with_capacity(64);
    b.extend_from_slice(&[WIRE_OK]);
    b
}

pub(super) trait StreamEncoder: Write + Send {
    fn output_buf(&mut self) -> &mut U8ArrayBuilder;
    fn finish_into_handle(self: Box<Self>) -> io::Result<*mut ObjHeader>;
}

pub(super) trait StreamDecoder: Send {
    fn offer_chunk(&mut self, chunk: &[u8]) -> bool;
    fn read_chunk(&mut self, output: &mut [u8]) -> io::Result<usize>;
}

impl StreamEncoder for GzEncoder<U8ArrayBuilder> {
    fn output_buf(&mut self) -> &mut U8ArrayBuilder {
        self.get_mut()
    }

    fn finish_into_handle(self: Box<Self>) -> io::Result<*mut ObjHeader> {
        (*self).finish().map(U8ArrayBuilder::finish)
    }
}

impl StreamDecoder for MultiGzDecoder<Feed> {
    fn offer_chunk(&mut self, chunk: &[u8]) -> bool {
        self.get_mut().offer(chunk)
    }

    fn read_chunk(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.read(output)
    }
}

static ACTIVE: Registry<Codec> = Registry::new();

pub(super) fn insert(id: i64, state: Codec) {
    ACTIVE.insert(id, state);
}

/// No codec has the number zero.
pub(super) fn register(state: Codec) -> i64 {
    ACTIVE.open(state).unwrap_or(0)
}

pub(super) fn take(id: i64) -> Option<Codec> {
    ACTIVE.take(id)
}

pub(super) fn encode_step<E: StreamEncoder>(
    id: i64,
    chunk: &[u8],
    extract: impl FnOnce(Codec) -> Option<Box<E>>,
    wrap: impl FnOnce(Box<E>) -> Codec,
) -> *mut ObjHeader {
    let Some(mut encoder) = take(id).and_then(extract) else {
        return alloc_u8_array(&[0]);
    };
    if chunk.len() > WINDOW || on_worker(|| encoder.write_all(chunk)).is_err() {
        return alloc_u8_array(&[0]);
    }
    let result = std::mem::replace(encoder.output_buf(), wire_ok_builder()).finish();
    insert(id, wrap(encoder));
    result
}

pub(super) fn finish_step<E: StreamEncoder>(
    id: i64,
    extract: impl FnOnce(Codec) -> Option<Box<E>>,
) -> *mut ObjHeader {
    let Some(encoder) = take(id).and_then(extract) else {
        return alloc_u8_array(&[0]);
    };
    match on_worker(|| encoder.finish_into_handle()) {
        Ok(handle) => handle,
        Err(_) => alloc_u8_array(&[0]),
    }
}

pub(super) fn feed_step<D: StreamDecoder>(
    id: i64,
    chunk: &[u8],
    extract: impl FnOnce(Codec) -> Option<Box<D>>,
    wrap: impl FnOnce(Box<D>) -> Codec,
) -> i64 {
    let Some(mut decoder) = take(id).and_then(extract) else {
        return 0;
    };
    if !decoder.offer_chunk(chunk) {
        return 0;
    }
    insert(id, wrap(decoder));
    1
}

// A payload (1, bytes...) is emitted before asking the source for more data.
// An empty payload is EOF, after validating all member checksums and lengths.
// Tag 2 means a single new input chunk is needed. Tag 0 is terminal corruption.
pub(super) fn decode_step<D: StreamDecoder>(
    id: i64,
    max: i64,
    extract: impl FnOnce(Codec) -> Option<Box<D>>,
    wrap: impl FnOnce(Box<D>) -> Codec,
) -> *mut ObjHeader {
    let Some(size) = read_size(max) else {
        return alloc_u8_array(&[0]);
    };
    let Some(decoder) = take(id).and_then(extract) else {
        return alloc_u8_array(&[0]);
    };
    let Some(total_cap) = size.checked_add(1) else {
        return alloc_u8_array(&[0]);
    };
    let mut decoder = Some(decoder);
    let result = try_alloc_u8_array_truncating(total_cap, |buf| {
        let Some((tag, payload)) = buf.split_first_mut() else {
            return Err(false);
        };
        *tag = WIRE_OK;
        let Some(mut dec) = decoder.take() else {
            return Err(false);
        };
        match on_worker(|| dec.read_chunk(payload)) {
            Ok(0) => Ok(1),
            Ok(n) => {
                insert(id, wrap(dec));
                Ok(n.saturating_add(1))
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                insert(id, wrap(dec));
                Err(true)
            }
            Err(_) => Err(false),
        }
    });
    match result {
        Ok(handle) => handle,
        Err(true) => alloc_u8_array(&[2]),
        Err(false) => alloc_u8_array(&[0]),
    }
}

fn abandon(id: i64) -> i64 {
    crate::batteries_sys::dispose::defer(move || drop(take(id)));
    0
}

buffer_export! {
    #[builtin("hash", "compress", "zip", Cleanup)]
    fn rt_codec_abandon(id: i64) -> i64 => abandon;
}
buffer_export! {
    #[builtin("hash", Allocate)]
    fn rt_sha256_writer() -> i64 => hash_start;
}
buffer_export! {
    #[builtin("hash", Allocate)]
    fn rt_sha256_update(id: i64, chunk: bytes) -> i64 => hash_update;
}
buffer_export! {
    #[builtin("hash", Allocate)]
    fn rt_sha256_finish(id: i64) -> NewBytes => hash_finish;
}

fn hash_start() -> i64 {
    register(Codec::Hash(Sha256::new()))
}

fn hash_update(id: i64, input: &[u8]) -> i64 {
    let Some(Codec::Hash(mut hash)) = take(id) else {
        return 0;
    };
    hash.update(input);
    insert(id, Codec::Hash(hash));
    1
}

fn hash_finish(id: i64) -> *mut ObjHeader {
    let Some(Codec::Hash(hash)) = take(id) else {
        return alloc_u8_array(&[]);
    };
    alloc_u8_array(&hash.finalize())
}

buffer_export! {
    #[builtin("compress", Allocate)]
    fn rt_gzip_encoder() -> i64 => encoder_start;
}
buffer_export! {
    #[builtin("compress", Allocate)]
    fn rt_gzip_write(id: i64, chunk: bytes) -> NewBytes => encode;
}
buffer_export! {
    #[builtin("compress", Allocate)]
    fn rt_gzip_finish(id: i64) -> NewBytes => encode_finish;
}

fn encoder_start() -> i64 {
    register(on_worker(|| {
        Codec::Encode(Box::new(GzEncoder::new(
            wire_ok_builder(),
            Compression::default(),
        )))
    }))
}

fn encode(id: i64, chunk: &[u8]) -> *mut ObjHeader {
    encode_step(
        id,
        chunk,
        |c| match c {
            Codec::Encode(enc) => Some(enc),
            _ => None,
        },
        Codec::Encode,
    )
}

fn encode_finish(id: i64) -> *mut ObjHeader {
    finish_step(id, |c| match c {
        Codec::Encode(enc) => Some(enc),
        _ => None,
    })
}

buffer_export! {
    #[builtin("compress", Allocate)]
    fn rt_gzip_decoder() -> i64 => decoder_start;
}
buffer_export! {
    #[builtin("compress", Allocate)]
    fn rt_gzip_feed(id: i64, chunk: bytes) -> i64 => feed;
}
buffer_export! {
    #[builtin("compress", Allocate)]
    fn rt_gzip_read(id: i64, max: i64) -> NewBytes => decode;
}

fn decoder_start() -> i64 {
    register(on_worker(|| {
        Codec::Decode(Box::new(MultiGzDecoder::new(Feed::default())))
    }))
}

fn feed(id: i64, chunk: &[u8]) -> i64 {
    feed_step(
        id,
        chunk,
        |c| match c {
            Codec::Decode(dec) => Some(dec),
            _ => None,
        },
        Codec::Decode,
    )
}

fn decode(id: i64, max: i64) -> *mut ObjHeader {
    decode_step(
        id,
        max,
        |c| match c {
            Codec::Decode(dec) => Some(dec),
            _ => None,
        },
        Codec::Decode,
    )
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use crate::sched::sysmon::RuntimeConfig;
    use crate::sched::task::TaskTerminal;
    use crate::sched::worker::{Runtime, current_task, rt_scoped_mask_set, yield_current_task};
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn cancellation_disposes_unfinished_codecs_without_finishing_the_sink() {
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let (send, started) = mpsc::channel();
        let owner = rt
            .spawn(move || {
                let ids = [hash_start(), encoder_start(), decoder_start()];
                assert_eq!(hash_update(ids[0], b"partial"), 1);
                assert_eq!(feed(ids[2], &[0x1f, 0x8b]), 1);
                // SAFETY: A null pointer selects this worker's current task.
                assert_eq!(unsafe { rt_scoped_mask_set(core::ptr::null_mut(), 1) }, 0);
                for id in ids {
                    abandon(id);
                }
                send.send(ids).unwrap();
                let task = current_task().unwrap();
                while !task.park.is_cancel_sticky() {
                    yield_current_task();
                }
            })
            .unwrap();
        let ids = started.recv_timeout(Duration::from_secs(5)).unwrap();
        for id in ids {
            assert!(ACTIVE.read(id, |_| ()).is_some());
        }
        rt.cancel(&owner, 0);
        assert_eq!(owner.join_blocking(), TaskTerminal::Completed);
        for id in ids {
            assert!(ACTIVE.read(id, |_| ()).is_none());
        }
        rt.shutdown();
    }
}
