//! Incremental codec state never retains an input slice or a Finch object.
//! The lock protects only handle lookup and replacement. The task-local
//! owner checks out its state across computation, without holding a lock
//! during compression or a callback into a reader or writer.
use super::codec_input::{Feed, WINDOW, read_size};
use crate::batteries::input::buffer_export;
use crate::batteries::wire::{alloc_u8_array, wire_ok};
use crate::sched::native::on_worker;
use finch_abi::ObjHeader;
use flate2::{Compression, bufread::MultiGzDecoder, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

pub(super) enum Codec {
    Zip(Box<super::zip_stream::Decoder>),
    Deflate(Box<flate2::write::DeflateEncoder<Vec<u8>>>),
    Hash(Sha256),
    Encode(Box<GzEncoder<Vec<u8>>>),
    Decode(Box<MultiGzDecoder<Feed>>),
}

static ACTIVE: Mutex<BTreeMap<i64, Codec>> = Mutex::new(BTreeMap::new());

pub(super) fn insert(id: i64, state: Codec) {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, state);
}

pub(super) fn register(state: Codec) -> i64 {
    static NEXT: AtomicI64 = AtomicI64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    insert(id, state);
    id
}

pub(super) fn take(id: i64) -> Option<Codec> {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(&id)
}

fn abandon(id: i64) -> i64 {
    super::dispose::defer(move || drop(take(id)));
    0
}

buffer_export! { fn rt_codec_abandon(id: i64) -> i64 => abandon; }
buffer_export! { fn rt_sha256_writer() -> i64 => hash_start; }
buffer_export! { fn rt_sha256_update(id: i64, chunk: bytes) -> i64 => hash_update; }
buffer_export! { fn rt_sha256_finish(id: i64) -> *mut ObjHeader => hash_finish; }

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

buffer_export! { fn rt_gzip_encoder() -> i64 => encoder_start; }
buffer_export! { fn rt_gzip_write(id: i64, chunk: bytes) -> *mut ObjHeader => encode; }
buffer_export! { fn rt_gzip_finish(id: i64) -> *mut ObjHeader => encode_finish; }

fn encoder_start() -> i64 {
    register(on_worker(|| {
        Codec::Encode(Box::new(GzEncoder::new(Vec::new(), Compression::default())))
    }))
}

fn encode(id: i64, chunk: &[u8]) -> *mut ObjHeader {
    let Some(Codec::Encode(mut encoder)) = take(id) else {
        return alloc_u8_array(&[0]);
    };
    if chunk.len() > WINDOW || on_worker(|| encoder.write_all(chunk)).is_err() {
        return alloc_u8_array(&[0]);
    }
    let result = wire_ok(encoder.get_ref());
    encoder.get_mut().clear();
    insert(id, Codec::Encode(encoder));
    result
}

fn encode_finish(id: i64) -> *mut ObjHeader {
    let Some(Codec::Encode(encoder)) = take(id) else {
        return alloc_u8_array(&[0]);
    };
    match on_worker(|| encoder.finish()) {
        Ok(output) => wire_ok(&output),
        Err(_) => alloc_u8_array(&[0]),
    }
}

buffer_export! { fn rt_gzip_decoder() -> i64 => decoder_start; }
buffer_export! { fn rt_gzip_feed(id: i64, chunk: bytes) -> i64 => feed; }
buffer_export! { fn rt_gzip_read(id: i64, max: i64) -> *mut ObjHeader => decode; }

fn decoder_start() -> i64 {
    register(on_worker(|| {
        Codec::Decode(Box::new(MultiGzDecoder::new(Feed::default())))
    }))
}

fn feed(id: i64, chunk: &[u8]) -> i64 {
    let Some(Codec::Decode(mut decoder)) = take(id) else {
        return 0;
    };
    if !decoder.get_mut().offer(chunk) {
        return 0;
    }
    insert(id, Codec::Decode(decoder));
    1
}

// A payload (1, bytes...) is emitted before asking the source for more data.
// An empty payload is EOF, after validating all member checksums and lengths.
// Tag 2 means a single new input chunk is needed. Tag 0 is terminal corruption.
fn decode(id: i64, max: i64) -> *mut ObjHeader {
    let Some(size) = read_size(max) else {
        return alloc_u8_array(&[0]);
    };
    let Some(Codec::Decode(mut decoder)) = take(id) else {
        return alloc_u8_array(&[0]);
    };
    let mut output = vec![0; size];
    let result = match on_worker(|| decoder.read(&mut output)) {
        Ok(0) => return wire_ok(&[]),
        Ok(n) => wire_ok(&output[..n]),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => alloc_u8_array(&[2]),
        Err(_) => return alloc_u8_array(&[0]),
    };
    insert(id, Codec::Decode(decoder));
    result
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
            assert!(ACTIVE.lock().unwrap().contains_key(&id));
        }
        rt.cancel(&owner, 0);
        assert_eq!(owner.join_blocking(), TaskTerminal::Completed);
        for id in ids {
            assert!(!ACTIVE.lock().unwrap().contains_key(&id));
        }
        rt.shutdown();
    }
}
