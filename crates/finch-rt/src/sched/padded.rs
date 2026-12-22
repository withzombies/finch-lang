//! Words that different workers write must not share a cache line.

use std::ops::Deref;

/// A value on cache lines of its own.
#[derive(Default)]
#[repr(align(128))]
pub(crate) struct Padded<T>(pub(crate) T);

const _: () = assert!(align_of::<Padded<u8>>() == finch_abi::CACHE_LINE_BYTES);

impl<T> Deref for Padded<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}
