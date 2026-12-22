//! Optional output words and borrowed input buffers. No operating system,
//! worker or callback model is involved in these checks.
use crate::collections::array::{array_free_storage_only, rt_array_data_ptr};
use crate::collections::string::{string_free_storage_only, string_from_str};
use crate::ffi::{Input, borrow_finch_string, output_slot, write_out_slot, write_out_slot_with};
use crate::io::finch_io::alloc_finch_u8_array;
use core::mem::MaybeUninit;
use core::ptr;
use finch_abi::{BufferHeader, ObjHeader};

// Presence alone is not enough. Two result words can be adjacent, and
// the destination returned by the adapter must point to the right one.
pub(crate) fn same_destination<T>(expected: *mut T, dest: &Option<&mut MaybeUninit<T>>) -> bool {
    match dest {
        None => expected.is_null(),
        Some(slot) => ptr::eq(slot.as_ptr(), expected),
    }
}

fn checked_word(value: u64, second: bool, omitted: bool) {
    let mut words = [!value; 2];
    let index = usize::from(second);
    let expected = if omitted {
        ptr::null_mut()
    } else {
        &raw mut words[index]
    };
    let mut out = expected;
    // SAFETY: This argument selects one writable word or null.
    let dest = unsafe { output_slot(&mut out) };
    assert!(
        same_destination(expected, &dest),
        "destination must select exactly the requested slot"
    );
    if let Some(word) = dest {
        word.write(value);
    }
    assert_eq!(out, expected);
    assert_eq!(words[index], if omitted { !value } else { value });
    assert_eq!(words[1 - index], !value);
    #[cfg(kani)]
    {
        kani::cover!(omitted, "a declined result");
        kani::cover!(!omitted && !second && value == u64::MAX, "first word");
        kani::cover!(!omitted && second && value == 0, "second word");
    }
}

#[cfg_attr(kani, kani::proof_for_contract(crate::ffi::output_slot))]
pub(super) fn proof_foreign_destination_contract() {
    #[cfg(kani)]
    checked_word(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for second in [false, true] {
        checked_word(17, second, true);
        checked_word(u64::MAX, second, false);
        checked_word(0, second, false);
    }
}

// Model the 64-bit ABI word without exposing any pointer as an integer.
// The producer is observable even when its result is discarded.
fn deliver(value: u64, omitted: bool) {
    let mut calls = 0usize;
    let mut published = !value;
    let output = if omitted {
        ptr::null_mut()
    } else {
        &raw mut published
    };
    let produce = || {
        calls += 1;
        value
    };
    // SAFETY: The local result word is exclusive or omitted.
    unsafe { write_out_slot_with(output, produce) };
    assert!(
        calls == usize::from(!omitted),
        "an owned result needs exactly one willing recipient"
    );
    assert!(
        published == if omitted { !value } else { value },
        "deliver the produced result to the caller"
    );
    let mut scalar = !value;
    let word = if omitted {
        ptr::null_mut()
    } else {
        &raw mut scalar
    };
    // SAFETY: The eager scalar writer has the same destination contract.
    unsafe { write_out_slot(word, value) };
    assert!(
        scalar == published,
        "eager output must preserve the selected value"
    );
    #[cfg(kani)]
    {
        kani::cover!(omitted && calls == 0, "omission skips the producer");
        kani::cover!(!omitted && value == 0, "the empty handle is a value");
        kani::cover!(!omitted && value == u64::MAX, "deliver all 64 bits");
    }
}

#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_foreign_buffer_delivery() {
    #[cfg(kani)]
    deliver(kani::any(), kani::any());
    #[cfg(not(kani))]
    for omitted in [false, true] {
        deliver(0, omitted);
        deliver(u64::MAX, omitted);
    }
}

fn check_text(omitted: bool) {
    let mut published = ptr::null_mut::<BufferHeader>();
    let out = if omitted {
        ptr::null_mut()
    } else {
        &raw mut published
    };
    let mut created = ptr::null_mut();
    let produce = || {
        created = string_from_str("é\0");
        created
    };
    // SAFETY: The supplied typed slot receives sole ownership. Avoid
    // converting the handle to an integer in this provenance check.
    unsafe { write_out_slot_with(out, produce) };
    assert!(
        created.is_null() == omitted,
        "declining text must skip allocation"
    );
    assert_eq!(published, created);
    let slot = published.cast::<ObjHeader>().cast_const();
    let string = published.cast_const();
    // SAFETY: This is null or our newly owned string. Both views expire
    // before releasing the allocation. No string has child references.
    unsafe {
        let input = Input::from_slot(&slot);
        let value = borrow_finch_string(&string);
        if omitted {
            assert!(value.is_empty());
            assert_eq!(input.text(), Ok(""));
        } else {
            assert!(input.text() == Ok("é\0"), "text retains embedded NUL");
            assert_eq!(input.bytes().as_ptr(), value.as_ptr());
            assert!((*published).is_uniquely_owned());
            string_free_storage_only(published.cast());
        }
    }
    #[cfg(kani)]
    {
        kani::cover!(omitted, "no allocation for a declined string");
        kani::cover!(!omitted, "live UTF-8 followed by a zero byte");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_foreign_string_view() {
    #[cfg(kani)]
    check_text(kani::any());
    #[cfg(not(kani))]
    {
        check_text(true);
        check_text(false);
    }
}

fn check_bytes(byte: u8) {
    let mut published = ptr::null_mut::<BufferHeader>();
    let produce = || alloc_finch_u8_array(&[0, byte]);
    // SAFETY: The handle slot is exclusively writable and receives one claim.
    unsafe { write_out_slot_with(&raw mut published, produce) };
    assert!(!published.is_null());
    let slot = published.cast::<ObjHeader>().cast_const();
    // SAFETY: The two-byte buffer remains immutable throughout both views.
    // Neither byte needs a destructor. Release the original storage once.
    unsafe {
        let input = Input::from_slot(&slot);
        let bytes = input.bytes();
        assert!(
            bytes.len() == 2 && bytes[0] == 0 && bytes[1] == byte,
            "binary input retains every byte"
        );
        assert_eq!(bytes.as_ptr(), rt_array_data_ptr(published));
        assert!(
            input.checked_text().is_ok() == byte.is_ascii(),
            "a final non-ASCII byte cannot complete a UTF-8 character"
        );
        assert!((*published).is_uniquely_owned());
        array_free_storage_only(published.cast());
    }
    #[cfg(kani)]
    {
        kani::cover!(byte == 0, "binary zeroes");
        kani::cover!(byte == 255, "non-UTF-8 bytes");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_foreign_binary_view() {
    #[cfg(kani)]
    check_bytes(kani::any());
    #[cfg(not(kani))]
    for byte in [0, 127, 128, 255] {
        check_bytes(byte);
    }
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    proof_foreign_destination_contract();
    proof_foreign_buffer_delivery();
    proof_foreign_string_view();
    proof_foreign_binary_view();
}

#[test]
fn slot_and_buffer_cases() {
    smoke();
}
