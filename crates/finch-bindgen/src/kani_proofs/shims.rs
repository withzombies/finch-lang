//! Production kernels embedded by the generator. Each harness owns the
//! storage it lends. They exercise concrete ABI shapes, without assuming
//! that arbitrary caller-provided addresses can be validated in Rust.
use crate::shim_gen as __finch_free_guard;
use crate::shim_gen as __finch_slice_guard;
use core::{cell::Cell, ptr};
use finch_abi::shim_buf as __finch_buffer_abi;

#[path = "../shim_gen/handles.rs"]
mod handles;
#[path = "../shim_gen/output.rs"]
mod output;
#[path = "../shim_gen/owned_buf.rs"]
mod owned_buf;
#[path = "../shim_gen/spans.rs"]
mod spans;

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub fn proof_shim_spans() {
    #[cfg(kani)]
    check_spans(kani::any(), kani::any());
    #[cfg(not(kani))]
    for shape in 0..8 {
        check_spans(shape, 0xff);
    }
}

fn check_spans(size: u8, byte: u8) {
    let len = usize::from(size % 4);
    let interior = size & 4 != 0;
    let storage = if interior {
        [42, byte, 0, !byte]
    } else {
        [byte, 0, !byte, 42]
    };
    let raw = match (len, interior) {
        (0, false) => ptr::null(),
        (0, true) => storage.as_ptr().wrapping_add(storage.len()),
        (_, false) => storage.as_ptr(),
        (_, true) => storage.as_ptr().wrapping_add(1),
    };
    // SAFETY: The nonempty range lies wholly inside the immutable array.
    let bytes = unsafe { spans::bytes(raw, len) };
    assert!(bytes.len() == len, "span changed length");
    if len != 0 {
        assert!(ptr::eq(bytes.as_ptr(), raw), "span must borrow its input");
        assert!(bytes[0] == byte, "span lost first byte");
    }
    if len == 3 {
        assert!(bytes[1] == 0 && bytes[2] == !byte, "span truncated at NUL");
    }
    let expected = match len {
        0 => "",
        1 => "\0",
        2 => "é",
        _ => "雪",
    };
    let text_ptr = if len == 0 {
        ptr::null()
    } else {
        expected.as_ptr()
    };
    // SAFETY: Each UTF-8 literal contains exactly len bytes.
    let text = unsafe { spans::text(text_ptr, len) };
    assert!(text == expected, "text changed its bytes");
    #[cfg(kani)]
    {
        kani::cover!(len == 0 && !interior, "empty null input");
        kani::cover!(len == 0 && interior, "empty input at the end of storage");
        kani::cover!(
            len == 3 && interior,
            "interior span ending at the allocation boundary"
        );
        kani::cover!(
            len == 1 && byte == 255,
            "binary input alongside a NUL string"
        );
        kani::cover!(len == 2, "two-byte scalar");
        kani::cover!(len == 3, "three-byte scalar and interior NUL");
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_shim_owned_buffer() {
    #[cfg(kani)]
    check_buffer(kani::any(), kani::any());
    #[cfg(not(kani))]
    for size in 0..=4 {
        check_buffer(size, 17);
    }
}

fn check_buffer(size: u8, byte: u8) {
    let shape = size % 4;
    // Never initialize the unused suffix. Reclaim may not read it.
    let mut source = Vec::with_capacity(if shape == 0 { 0 } else { 2 });
    if shape >= 2 {
        source.push(byte);
    }
    if shape == 3 {
        source.push(!byte);
    }
    let original = (source.as_ptr(), source.len(), source.capacity());
    let record = owned_buf::transfer(source);
    assert!(
        ptr::eq(record.ptr, original.0),
        "transfer changed allocation"
    );
    assert!(record.len == original.1, "transfer changed length");
    assert!(record.cap == original.2, "transfer lost spare capacity");
    let sentinel = shape == 0 && size & 4 != 0;
    let raw = if sentinel {
        ptr::null_mut()
    } else {
        record.ptr
    };
    // SAFETY: This is the original record or the empty sentinel. No alias survives.
    let reclaimed = unsafe { owned_buf::reclaim(raw, record.len, record.cap) };
    assert!(reclaimed.len() == original.1, "reclaim changed length");
    assert!(
        reclaimed.capacity() == original.2,
        "reclaim changed capacity"
    );
    if original.2 > 0 {
        assert!(
            ptr::eq(reclaimed.as_ptr(), original.0),
            "reclaim replaced storage"
        );
    }
    if shape >= 2 {
        assert!(reclaimed[0] == byte, "reclaim changed first byte");
    }
    if shape == 3 {
        assert!(reclaimed[1] == !byte, "reclaim changed last byte");
    }
    drop(reclaimed);
    #[cfg(kani)]
    {
        kani::cover!(shape == 0 && !sentinel, "unallocated empty buffer");
        kani::cover!(sentinel, "null empty record");
        kani::cover!(shape == 1, "empty buffer retaining an allocation");
        kani::cover!(shape == 2, "partial buffer");
        kani::cover!(shape == 3, "full buffer");
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_shim_handle() {
    #[cfg(kani)]
    check_handle(kani::any(), kani::any());
    #[cfg(not(kani))]
    for route in 0..5 {
        check_handle(route, 42);
    }
}

fn check_handle(route: u8, byte: u8) {
    struct Item<'a> {
        value: u8,
        drops: &'a Cell<u8>,
    }
    impl Drop for Item<'_> {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    let route = route % 5;
    if route == 4 {
        #[repr(align(8))]
        struct Token;
        let token = Box::into_raw(Box::new(Token));
        // SAFETY: This is a live, aligned zero-sized box with no allocation.
        let borrowed = unsafe { handles::shared::<Token>(token.cast()) };
        assert!(
            ptr::eq(borrowed, token),
            "zero-sized handle changed identity"
        );
        // SAFETY: The borrow ended. This sole owner returns the same token.
        unsafe { handles::release::<Token>(token.cast()) };
        #[cfg(kani)]
        kani::cover!(token.is_aligned(), "aligned zero-sized handle");
        return;
    }
    let drops = Cell::new(0);
    let mut raw: *mut u8 = if route < 2 {
        ptr::null_mut()
    } else {
        Box::into_raw(Box::new(Item {
            value: byte,
            drops: &drops,
        }))
        .cast()
    };
    if !raw.is_null() {
        // SAFETY: A single owner lends the live handle in disjoint intervals.
        let before = unsafe { handles::shared::<Item>(raw) }.value;
        assert!(before == byte, "shared borrow lost the handle");
        // SAFETY: The shared borrow ended before this exclusive borrow.
        unsafe { handles::exclusive::<Item>(raw) }.value = !byte;
        // SAFETY: The write ended, with the allocation still live.
        let after = unsafe { handles::shared::<Item>(raw) }.value;
        assert!(after == !byte, "exclusive mutation was not visible");
    }
    if route == 3 {
        // SAFETY: The call consumes this allocation instead of a final release.
        let moved = *unsafe { handles::take::<Item>(raw) };
        assert!(
            moved.value == !byte,
            "consuming call lost the updated value"
        );
        assert!(drops.get() == 0, "consumed value dropped before use");
        drop(moved);
    } else {
        let slot = if route == 0 {
            ptr::null_mut()
        } else {
            ptr::from_mut(&mut raw).cast()
        };
        // SAFETY: The slot is absent or holds one initialized handle.
        let handle = unsafe { handles::payload(slot) };
        assert!(ptr::eq(handle, raw), "ARC hook lost its payload");
        // SAFETY: This is the only final release of the unconsumed handle.
        unsafe { handles::release::<Item>(handle) };
    }
    assert!(drops.get() == u8::from(route >= 2), "handle release count");
    #[cfg(kani)]
    {
        kani::cover!(route == 0, "absent ARC payload");
        kani::cover!(route == 1, "empty handle in a live payload");
        kani::cover!(route == 2, "borrow, mutate and final release");
        kani::cover!(route == 3, "borrow, mutate and consume");
    }
}

#[cfg_attr(kani, kani::proof)]
pub fn proof_shim_output() {
    #[cfg(kani)]
    check_output(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for (present, null) in [(false, true), (false, false), (true, false)] {
        check_output(present, null, 23);
    }
}

fn check_output(present: bool, null: bool, byte: u8) {
    let value = u16::from(byte);
    let mut payload = [7u16, 256, 11];
    let mut tag = core::mem::MaybeUninit::<u8>::uninit();
    let out = if !present && null {
        ptr::null_mut()
    } else {
        &mut payload[1]
    };
    // SAFETY: A live, exclusive middle slot is provided whenever Some is active.
    let has = unsafe { output::optional(out, present.then_some(value)) };
    // SAFETY: This separate tag slot is always live and writable.
    unsafe { output::write(tag.as_mut_ptr(), has) };
    // SAFETY: The write above initialized the entire tag on both paths.
    let tag = unsafe { tag.assume_init() };
    assert!(tag == u8::from(present), "option presence tag mismatch");
    assert!(
        payload[1] == if present { value } else { 256 },
        "wrong option payload"
    );
    assert!(
        payload[0] == 7 && payload[2] == 11,
        "wrote outside the output slot"
    );
    #[cfg(kani)]
    {
        kani::cover!(!present && null, "None with absent output");
        kani::cover!(!present && !null, "None keeps a provided output untouched");
        kani::cover!(present && byte == 0, "Some zero");
        kani::cover!(present && byte == 255, "Some high byte");
    }
}
