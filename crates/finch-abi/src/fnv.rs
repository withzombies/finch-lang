//! FNV-1a with 64 bits, written once for the toolchain crates that keep its
//! values: the type ids and the summary fingerprint of `finch-bindgen` and the
//! type ids of `finch-codegen` are stored in generated code and compared
//! across builds, so the function may never give another number for the same
//! bytes. The tests pin it.
//!
//! Framing (separators, length prefixes) is the business of the caller.
//!
//! Two copies stay on purpose. `finch-stamp` has no dependencies, because
//! build scripts use it. The proof model in
//! `finch-rt/src/kani_proofs/mega_utf8_codec.rs` is a model and not this code.

/// The state before the first byte.
pub const FNV1A64_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

const FNV1A64_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Continues the hash `state` with `bytes`. Start from [`FNV1A64_BASIS`].
/// Two calls give what one call on the joined bytes gives.
#[must_use]
pub const fn fnv1a64(mut state: u64, bytes: &[u8]) -> u64 {
    let mut index = 0;
    while index < bytes.len() {
        state = (state ^ bytes[index] as u64).wrapping_mul(FNV1A64_PRIME);
        index += 1;
    }
    state
}

#[cfg(test)]
mod tests {
    use super::{FNV1A64_BASIS, fnv1a64};

    #[test]
    fn known_inputs_give_the_published_values() {
        assert_eq!(fnv1a64(FNV1A64_BASIS, b""), FNV1A64_BASIS);
        assert_eq!(fnv1a64(FNV1A64_BASIS, b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(FNV1A64_BASIS, b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn two_calls_equal_one_call_on_the_joined_bytes() {
        let whole = fnv1a64(FNV1A64_BASIS, b"finch-rust-opaque");
        let chained = fnv1a64(fnv1a64(FNV1A64_BASIS, b"finch-"), b"rust-opaque");
        assert_eq!(chained, whole);
    }
}
