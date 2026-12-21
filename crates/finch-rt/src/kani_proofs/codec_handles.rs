//! Check decoder output slots, document links and cache identity.
//! The cache uses a small payload to bound drop glue. Native and Miri tests
//! exercise full parser trees, record growth, mutex poisoning and concurrency.
use crate::codec::{
    CodecNode, Document, RtCodecHandle, cached_value, indexed, rt_codec_dec_boolean,
    rt_codec_dec_check_unknown, rt_codec_dec_free, rt_codec_dec_integer, rt_codec_dec_is_null,
    rt_codec_dec_record, rt_codec_dec_string, rt_codec_parse_json, rt_codec_parse_tiny,
    rt_codec_rec_field_decoder,
};
use core::ptr::null_mut;
use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};
use std::sync::Arc;

mod encoding;
mod outputs;

// A universally quantified byte offset checks every position without
// unrolling memcmp over entire diagnostics or decimal strings.
pub(super) fn same_bytes(actual: &str, expected: &str) -> bool {
    #[cfg(kani)]
    {
        let i: usize = kani::any();
        actual.len() == expected.len()
            && (i >= expected.len() || actual.as_bytes()[i] == expected.as_bytes()[i])
    }
    #[cfg(not(kani))]
    {
        actual == expected
    }
}

/// # Safety
/// The caller transfers a freshly allocated, unshared Finch string.
unsafe fn check_text(handle: *mut BufferHeader, expected: &str) {
    assert!(!handle.is_null());
    // SAFETY: This leaf has one claim, no children and no weak references.
    // Its borrowed bytes are no longer used when storage is released.
    unsafe {
        assert!((*handle).is_uniquely_owned());
        assert!(
            same_bytes(crate::collections::string::string_as_str(handle), expected),
            "owned text must preserve every byte"
        );
        crate::collections::string::string_free_storage_only(handle.cast());
    }
}

// The symbolic traces borrow the production arena in one thread. A
// RefCell checks each exclusive borrow without invoking an OS primitive.
// Native and Miri checks exercise the production lock and poison recovery.
#[cfg(kani)]
pub(crate) struct ArenaLock<T>(core::cell::RefCell<T>);

#[cfg(kani)]
impl<T> ArenaLock<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(core::cell::RefCell::new(value))
    }

    pub(crate) fn lock(&self) -> std::sync::LockResult<core::cell::RefMut<'_, T>> {
        let Ok(arena) = self.0.try_borrow_mut() else {
            panic!("overlapping exclusive borrows of the decoder arena")
        };
        Ok(arena)
    }
}

#[cfg(kani)]
fn no_string(_: &str) -> *mut BufferHeader {
    panic!("no decoder error output was requested")
}

// Root reads borrow the existing owner. A child read must temporarily
// pin exactly that document and release its claim when the view ends.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
pub(super) fn proof_codec_document_reads() {
    let owner = Arc::new(17u8);
    let root = Document::Root(Arc::clone(&owner));
    let read = root.get();
    let borrowed = read.as_deref().is_some_and(|doc| Arc::ptr_eq(doc, &owner))
        && Arc::strong_count(&owner) == 2;
    assert!(borrowed, "the root read must reuse its existing owner");
    drop(read);
    let child = Document::child(&owner);
    let pin = child.get();
    let retained = pin.as_deref().is_some_and(|doc| Arc::ptr_eq(doc, &owner))
        && Arc::strong_count(&owner) == 3;
    assert!(retained, "a child read takes exactly one temporary claim");
    drop(root);
    drop(owner);
    let live = pin
        .as_deref()
        .is_some_and(|doc| **doc == 17 && Arc::strong_count(doc) == 1);
    assert!(live, "the borrowed child view must pin its document");
    drop(pin);
    let expired = child.get().is_none();
    assert!(expired, "the last view releases its temporary claim");
    #[cfg(kani)]
    {
        kani::cover!(borrowed, "root read without an extra claim");
        kani::cover!(
            retained && live && expired,
            "temporary child owner and release"
        );
    }
}

/// The same cache operation and strong/weak link as actual value decoders.
/// The scalar represents an immutable document. Drop the owner before the
/// slot so even an accidentally strong back edge is observable.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
pub(super) fn proof_codec_borrowed_values() {
    let owner = Arc::new(17u8);
    let mut slots = [None];
    let make = |index| Arc::new((Document::child(&owner), index));
    let first = cached_value(&mut slots, 0, make);
    assert!(!first.is_null(), "a valid node receives a borrowed decoder");
    let again = cached_value(&mut slots, 0, make);
    assert!(
        first == again,
        "the same value must reuse its original handle"
    );
    // SAFETY: The original cache slot is live. Its handle is read-only.
    let child = unsafe { &*first };
    assert!(child.1 == 0, "the original handle must name its own node");
    let live = child
        .0
        .get()
        .is_some_and(|value| Arc::ptr_eq(&value, &owner));
    assert!(live, "the borrowed value must refer to its own document");
    drop(owner);
    let gone = child.0.get().is_none();
    assert!(gone, "the child must not retain the root document");
    #[cfg(kani)]
    kani::cover!(
        live && first == again && gone,
        "reused handle and final document release"
    );
}

fn scalar(value: i64) {
    let root = RtCodecHandle::parsed_fixture(vec![CodecNode::Int(i128::from(value))], 0);
    assert!(!root.is_null());
    let mut out = !value;
    // SAFETY: The parsed root is live for one scalar read and freed once.
    let gone = unsafe {
        let released = (*root).observe_release();
        assert!(
            rt_codec_dec_integer(root, &raw mut out, null_mut()) == -1 && out == value,
            "the parsed integer must reach the output slot intact"
        );
        rt_codec_dec_free(root);
        released()
    };
    assert!(gone, "free must release the last document owner");
    #[cfg(kani)]
    {
        kani::cover!(
            gone && out == i64::MIN,
            "released the minimum signed integer"
        );
        kani::cover!(
            gone && out == i64::MAX,
            "released the maximum signed integer"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, no_string)
)]
pub(super) fn proof_codec_integer_root() {
    #[cfg(kani)]
    scalar(kani::any());
    #[cfg(not(kani))]
    {
        scalar(i64::MIN);
        scalar(i64::MAX);
    }
}

/// The borrowed element must have the requested address even if multiple
/// elements in the array compare equal.
pub(crate) fn exact_index<T>(items: &[T], index: i64, actual: &Option<&T>) -> bool {
    let valid = index >= 0 && (index as u64) < items.len() as u64;
    match actual {
        Some(value) => valid && core::ptr::eq(*value, &items[index as usize]),
        None => !valid,
    }
}

fn check_index(index: i64, empty: bool, equal: bool) {
    let pair = [11usize, if equal { 11 } else { 23 }];
    let items = if empty { &pair[..0] } else { &pair[..] };
    let selected = indexed(items, index);
    let actual = selected.copied();
    let expected = match (empty, index) {
        (false, 0) => Some(11),
        (false, 1) => Some(if equal { 11 } else { 23 }),
        _ => None,
    };
    assert!(
        actual == expected && exact_index(items, index, &selected),
        "a lookup may return only the requested node"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            index == i64::MIN && actual.is_none(),
            "negative index refused"
        );
        kani::cover!(actual == Some(23), "last value accepted");
        kani::cover!(empty && index == 0 && actual.is_none(), "empty slice");
        kani::cover!(
            equal && index == 1 && actual == Some(11),
            "second element has the same value and a different address"
        );
        kani::cover!(
            index == 2 && actual.is_none(),
            "first index past the end refused"
        );
        kani::cover!(
            index == 1 << 32 && actual.is_none(),
            "no narrowing to a 32-bit offset"
        );
    }
}

#[cfg_attr(kani, kani::proof_for_contract(crate::codec::indexed))]
pub(super) fn proof_codec_list_bounds() {
    #[cfg(kani)]
    check_index(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for i in [i64::MIN, -1, 0, 1, 2, 1 << 32, i64::MAX] {
        check_index(i, true, false);
        check_index(i, false, true);
        check_index(i, false, false);
    }
}

fn absent_handle(skip: bool) {
    let untouched = std::ptr::dangling_mut::<RtCodecHandle>();
    let mut record = untouched;
    let mut value = 7u8;
    let mut text = std::ptr::dangling_mut::<BufferHeader>();
    let rec_out = if skip { null_mut() } else { &raw mut record };
    let bool_out = if skip { null_mut() } else { &raw mut value };
    let str_out = if skip { null_mut() } else { &raw mut text };
    // SAFETY: A null decoder is accepted. All supplied outputs are writable.
    // The sentinels in those slots are only compared, never dereferenced.
    unsafe {
        assert!(
            rt_codec_dec_record(null_mut(), EMPTY_BUFFER_HANDLE, rec_out, null_mut()) == 3
                && record == untouched,
            "absent input must not open a record"
        );
        assert!(rt_codec_rec_field_decoder(null_mut(), EMPTY_BUFFER_HANDLE).is_null());
        assert_eq!(rt_codec_dec_check_unknown(null_mut(), null_mut()), -1);
        assert_eq!(rt_codec_dec_is_null(null_mut()), 0);
        assert_eq!(rt_codec_dec_boolean(null_mut(), bool_out, null_mut()), 3);
        assert_eq!(rt_codec_dec_string(null_mut(), str_out, null_mut()), 3);
    }
    assert!(value == 7 && text == std::ptr::dangling_mut());
    #[cfg(kani)]
    {
        kani::cover!(skip && rec_out.is_null(), "all result slots omitted");
        kani::cover!(
            !skip && record == untouched && value == 7,
            "provided slots preserved"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, no_string)
)]
pub(super) fn proof_codec_null_outputs() {
    #[cfg(kani)]
    absent_handle(kani::any());
    #[cfg(not(kani))]
    {
        absent_handle(true);
        absent_handle(false);
    }
}

/// An empty buffer must fail before a root can be published. No error
/// string is requested, so allocating one would fail the Kani stub.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, no_string)
)]
pub(super) fn proof_codec_empty_input() {
    let marker = std::ptr::dangling_mut::<RtCodecHandle>();
    let mut decoder = marker;
    // SAFETY: Null denotes the empty string. The sentinel is never dereferenced.
    unsafe {
        assert!(
            rt_codec_parse_json(EMPTY_BUFFER_HANDLE, &raw mut decoder, null_mut()) == 0
                && decoder == marker,
            "empty JSON must leave the decoder slot untouched"
        );
        assert!(
            rt_codec_parse_tiny(EMPTY_BUFFER_HANDLE, &raw mut decoder, null_mut()) == 0
                && decoder == marker,
            "empty Tiny input must leave the decoder slot untouched"
        );
    }
    #[cfg(kani)]
    kani::cover!(decoder == marker, "both parsers declined the input");
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    proof_codec_document_reads();
    proof_codec_borrowed_values();
    proof_codec_integer_root();
    proof_codec_list_bounds();
    proof_codec_null_outputs();
    proof_codec_empty_input();
    outputs::smoke();
    encoding::smoke();
}

#[test]
fn value_handle_ownership() {
    smoke();
}
