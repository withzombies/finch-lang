//! Cache-line padding and fixed-size sharded mutex tables shared across
//! runtime subsystems.

use std::ops::Deref;
use std::sync::{LazyLock, Mutex, MutexGuard};

/// Default shard count for process-wide runtime tables.
pub(crate) const SHARDS: usize = 64;

/// A value on cache lines of its own so words written by different workers do
/// not share a cache line.
#[derive(Debug, Default)]
#[repr(align(128))]
pub(crate) struct Padded<T>(pub(crate) T);

const _: () = assert!(align_of::<Padded<u8>>() == finch_abi::CACHE_LINE_BYTES);

impl<T> Deref for Padded<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// Mix the high bits as well. Heap addresses are aligned and many actors have
/// the same allocation size. Consecutive task IDs must spread out too.
pub(crate) fn shard_of(key: u64, shards: usize) -> usize {
    (key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - shards.ilog2())) as usize
}

/// One lazily initialized cache-line-aligned mutex shard.
#[repr(align(128))]
pub(crate) struct Shard<T>(LazyLock<Mutex<T>>);

const _: () = assert!(align_of::<Shard<()>>() == finch_abi::CACHE_LINE_BYTES);

impl<T: Default> Shard<T> {
    pub(crate) const fn new() -> Self {
        Self(LazyLock::new(Mutex::default))
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }
}
