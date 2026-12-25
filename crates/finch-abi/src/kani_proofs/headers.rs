//! Check the published bit positions and signed counts independently of
//! the masks and decoders used by the implementation.
use super::ABI_KANI_DESC;
use crate::header::{
    BUFFER_HEADER_SIZE, BufferHeader, CycleColor, EMPTY_BUFFER_HANDLE, ObjHeader, RcMode,
    UNCOUNTED, aligned_payload_offset, buffer_cap, buffer_data_ptr, buffer_len,
    is_empty_buffer_handle, pack_tagged_desc, unpack_buffered, unpack_cycle_color, unpack_desc_ptr,
};
use core::ptr;
use core::sync::atomic::Ordering::{Acquire, Relaxed};

fn color(word: usize) -> CycleColor {
    match word % 4 {
        0 => CycleColor::Black,
        1 => CycleColor::Gray,
        2 => CycleColor::White,
        _ => CycleColor::Purple,
    }
}

pub(super) fn tags(raw: usize, next: usize, count: isize) {
    // Each word represents an aligned address and one of eight original
    // states. Only inspect the address of this synthetic pointer.
    let address = raw & !7;
    let initial = color(raw);
    let buffered = raw & 4 != 0;
    let packed = pack_tagged_desc(ptr::without_provenance(address), initial, buffered);
    assert_eq!(
        packed.addr(),
        raw,
        "pack all three bits at their ABI positions"
    );
    assert_eq!(unpack_desc_ptr(packed).addr(), address);
    assert_eq!(
        unpack_cycle_color(packed),
        initial,
        "decode all four cycle colors"
    );
    assert_eq!(unpack_buffered(packed), buffered);

    // Start with a live descriptor in any prior state. Observe each update
    // before the next operation can hide a lost bit.
    static SECOND: crate::TypeDesc = crate::TypeDesc {
        type_id: 0xBBCC_DDEE,
        ..ABI_KANI_DESC
    };
    let selected = if raw & 8 != 0 {
        &SECOND
    } else {
        &ABI_KANI_DESC
    };
    let header = ObjHeader::new_local(selected);
    header.count.store(count, Relaxed);
    header
        .tagged_desc
        .store(pack_tagged_desc(selected, initial, buffered), Relaxed);
    header.set_cycle_color(color(next));
    assert_eq!(
        header.is_buffered(),
        buffered,
        "recoloring preserves suspect membership"
    );
    assert_eq!(
        header.cycle_color(),
        color(next),
        "recolor the existing descriptor"
    );
    assert_eq!(header.desc_ptr(), selected as *const _);

    header.set_buffered(next & 4 != 0);
    assert_eq!(
        header.is_buffered(),
        next & 4 != 0,
        "set or clear suspect membership"
    );
    assert_eq!(
        header.cycle_color(),
        color(next),
        "buffer updates preserve the color"
    );
    assert_eq!(header.tag_bits(), next & 7, "read all three tag bits");
    let combined = ObjHeader::new_local(selected);
    combined
        .tagged_desc
        .store(pack_tagged_desc(selected, initial, buffered), Relaxed);
    combined.set_color_and_buffered(color(next), next & 4 != 0);
    assert_eq!(
        combined.tag_bits(),
        next & 7,
        "combined tag store writes color and buffered together"
    );
    assert_eq!(combined.desc_ptr(), selected as *const _);
    assert_eq!(
        header.count.load(Acquire),
        count,
        "tags cannot change the reference count"
    );
    assert_eq!(header.desc_ptr(), selected as *const _);
    // SAFETY: The tagged pointer is derived from a live, aligned static.
    let desc = unsafe { header.desc() };
    assert!(ptr::eq(desc, selected), "borrow the selected descriptor");
    assert_eq!(
        desc.type_id, selected.type_id,
        "read through the untagged pointer"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            desc.type_id == SECOND.type_id && next & 7 == 7,
            "read through all three tags"
        );
        kani::cover!(
            raw & 7 == 7 && header.tag_bits() == 0,
            "clear a buffered purple suspect"
        );
        kani::cover!(
            raw & 7 == 0 && header.tag_bits() == 7,
            "record a new suspect"
        );
        kani::cover!(
            raw & 7 == 5 && header.tag_bits() == 6,
            "keep a buffered node during recoloring"
        );
    }
}

pub(super) fn offsets(bytes: usize, shift: u32) {
    // All nonzero power-of-two alignments. The last multiple is the
    // largest header whose rounded offset is representable.
    let align = 1_usize << (shift % usize::BITS);
    let last = usize::MAX - (align - 1);
    let header = bytes.min(last);
    let offset = aligned_payload_offset(header, align);
    assert_eq!(
        offset & (align - 1),
        0,
        "honor the requested payload alignment"
    );
    assert!(
        offset >= header && offset - header < align,
        "use the first aligned offset"
    );

    let data = BufferHeader::data_offset(align);
    assert_eq!(data & (align - 1), 0, "honor the buffer element alignment");
    assert!(
        data >= BUFFER_HEADER_SIZE && data - BUFFER_HEADER_SIZE < align,
        "allow only alignment padding"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            header == 1 && align == 8 && offset == 8,
            "pad a short header"
        );
        kani::cover!(header == 0 && offset == 0, "no prefix");
        kani::cover!(
            align > isize::MAX as usize && header == 1 && offset == align,
            "largest alignment"
        );
        kani::cover!(
            align == 16 && bytes == last && offset == last,
            "last representable aligned header"
        );
    }
}

pub(super) fn modes(word: isize, shared: bool) {
    let header = if shared {
        ObjHeader::new_shared(&ABI_KANI_DESC)
    } else {
        ObjHeader::new_local(&ABI_KANI_DESC)
    };
    assert_eq!(
        header.count.load(Relaxed),
        if shared { -1 } else { 1 },
        "start with one claim in the requested mode"
    );
    assert_eq!(
        header.tagged_desc.load(Relaxed).cast_const(),
        &raw const ABI_KANI_DESC,
        "start unbuffered and black"
    );

    header.count.store(word, Relaxed);
    assert_eq!(
        header.raw_count_word(Acquire),
        word,
        "preserve the signed count word"
    );
    let mode = header.mode(Acquire);
    let count = header.strong_count(Acquire);
    let unique = header.is_unique();
    assert_eq!(header.is_local(Acquire), word > 0);
    assert_eq!(header.is_shared(Acquire), word < 0);
    if word < 0 {
        assert_eq!(mode, RcMode::Shared);
        // Move one step toward zero before negating, including isize::MIN.
        assert_eq!(
            count,
            (-(word + 1)) as usize + 1,
            "decode the full negative range"
        );
    } else {
        assert_eq!(
            mode,
            if word == 0 {
                RcMode::Dead
            } else {
                RcMode::Local
            }
        );
        assert_eq!(count, word as usize);
    }
    assert_eq!(unique, count == 1, "only a single live owner is unique");
    #[cfg(kani)]
    {
        kani::cover!(word == isize::MIN && !unique, "most negative count word");
        kani::cover!(mode == RcMode::Dead && count == 0, "no live owner");
        kani::cover!(
            shared && mode == RcMode::Shared && unique,
            "single shared owner"
        );
        kani::cover!(
            !shared && mode == RcMode::Local && unique,
            "single local owner"
        );
    }
}

fn check_state(buf: &BufferHeader, word: isize, pins: usize) {
    assert_eq!(
        buf.header.count.load(Acquire),
        word,
        "pinning cannot change ownership"
    );
    assert_eq!(
        buf.foreign_borrows.load(Acquire),
        pins,
        "store the exact pin count"
    );
    assert_eq!(
        buf.is_uniquely_owned(),
        matches!(word, -1 | 1) && pins == 0,
        "every live pin blocks unique access"
    );
}

/// Nobody edits or frees a buffer that nobody counts, and it can be in
/// read-only memory. A pin must leave every byte of its header alone.
fn uncounted_pins(buf: &BufferHeader, pins: usize) {
    assert_eq!(
        buf.acquire_foreign_borrow(),
        1,
        "an uncounted buffer needs no pin"
    );
    check_state(buf, UNCOUNTED, pins);
    assert_eq!(
        buf.release_foreign_borrow(),
        0,
        "an uncounted buffer keeps no pin"
    );
    check_state(buf, UNCOUNTED, pins);
    #[cfg(kani)]
    kani::cover!(pins == 0, "borrow a text literal");
}

fn counted_pins(buf: &BufferHeader, word: isize, pins: usize) {
    if pins < usize::MAX {
        assert_eq!(
            buf.acquire_foreign_borrow(),
            pins + 1,
            "report the acquired pin"
        );
        check_state(buf, word, pins + 1);
        assert_eq!(
            buf.release_foreign_borrow(),
            pins,
            "report all remaining pins"
        );
        check_state(buf, word, pins);
    } else {
        // The public wrapper panics after this refusal. Check its atomic
        // update here, and test the panic boundary in native Rust.
        let before = buf.fetch_adjust_borrows(1);
        assert!(
            before == usize::MAX && buf.foreign_borrows.load(Relaxed) == usize::MAX,
            "overflow must leave every existing pin in place"
        );
        #[cfg(kani)]
        kani::cover!(
            word == -1 && !buf.is_uniquely_owned(),
            "overflow cannot authorize mutation"
        );
    }
    if pins > 0 {
        assert_eq!(
            buf.release_foreign_borrow(),
            pins - 1,
            "report all remaining pins"
        );
        check_state(buf, word, pins - 1);
        assert_eq!(
            buf.acquire_foreign_borrow(),
            pins,
            "report the acquired pin"
        );
        check_state(buf, word, pins);
    } else {
        let before = buf.fetch_adjust_borrows(-1);
        assert!(
            before == 0 && buf.foreign_borrows.load(Relaxed) == 0,
            "an unmatched release must leave the count at zero"
        );
        #[cfg(kani)]
        kani::cover!(
            word == 1 && buf.is_uniquely_owned(),
            "underflow cannot create pins"
        );
    }
}

/// Each legal edge starts from an arbitrary representable count. Taking
/// and returning one pin is an identity, as is the reverse order.
pub(super) fn pins(word: isize, pins: usize, shared: bool, a: usize, b: usize, shift: u32) {
    let (len, cap) = (a.min(b), a.max(b));
    let buf = if shared {
        BufferHeader::new_shared(&ABI_KANI_DESC, len, cap)
    } else {
        BufferHeader::new_local(&ABI_KANI_DESC, len, cap)
    };
    assert_eq!(
        buf.header.count.load(Relaxed),
        if shared { -1 } else { 1 },
        "preserve the requested buffer mode"
    );
    assert_eq!(
        buf.foreign_borrows.load(Relaxed),
        0,
        "a fresh buffer starts unpinned"
    );
    assert_eq!(buf.header.desc_ptr(), &raw const ABI_KANI_DESC);
    buf.header.count.store(word, Relaxed);
    buf.foreign_borrows.store(pins, Relaxed);
    check_state(&buf, word, pins);
    if word == UNCOUNTED {
        uncounted_pins(&buf, pins);
    } else {
        counted_pins(&buf, word, pins);
    }
    #[cfg(kani)]
    {
        kani::cover!(
            word == 1 && pins == 0 && buf.is_uniquely_owned(),
            "return the first pin"
        );
        kani::cover!(word == -1 && pins == 1, "release the last shared pin");
        kani::cover!(
            word == 2 && pins == 0,
            "another owner prevents in-place edits"
        );
        kani::cover!(
            word == -1 && pins == usize::MAX - 1,
            "acquire the last representable pin"
        );
        kani::cover!(pins == usize::MAX, "release from a full counter");
        kani::cover!(cap > u32::MAX as usize && len == cap, "full-width length");
    }
    check_handles(&buf, len, cap, 1_usize << (shift % usize::BITS));
}

fn check_handles(buf: &BufferHeader, len: usize, cap: usize, align: usize) {
    assert!(is_empty_buffer_handle(EMPTY_BUFFER_HANDLE));
    assert!(!is_empty_buffer_handle(buf));
    // SAFETY: The null sentinel is supported and buf is a live header.
    // These calls read only the metadata. Never dereference the empty handle.
    unsafe {
        assert_eq!(buffer_len(EMPTY_BUFFER_HANDLE), 0);
        assert_eq!(buffer_cap(EMPTY_BUFFER_HANDLE), 0);
        let empty = buffer_data_ptr(EMPTY_BUFFER_HANDLE, align);
        assert!(!empty.is_null());
        assert_eq!(empty.addr() & (align - 1), 0, "honor empty slice alignment");
        assert_eq!(buffer_len(buf), len, "preserve the full buffer length");
        let capacity = buffer_cap(buf);
        assert_eq!(capacity, cap, "preserve the full buffer capacity");
        #[cfg(kani)]
        {
            kani::cover!(
                capacity > u32::MAX as usize && len < capacity,
                "long spare capacity"
            );
            kani::cover!(
                align > 16 && empty.addr() & (align - 1) == 0,
                "over-aligned empty handle"
            );
        }
    }

    // The same storage can model a small element at byte 40 or a
    // 16-byte element after padding. Use actual field locations as the oracle.
    #[repr(C, align(16))]
    struct Inline {
        header: BufferHeader,
        bytes: [u8; 8],
        wide: u128,
    }
    let mut inline = Inline {
        header: BufferHeader::new_local(&ABI_KANI_DESC, 1, 1),
        bytes: [42; 8],
        wide: 0x1122_3344_5566_7788,
    };
    let base = (&raw mut inline).cast::<BufferHeader>();
    let element_align = align.min(16);
    // SAFETY: base has provenance over the entire inline allocation, including
    // both initialized fields. The allocation is aligned to 16 bytes.
    let data = unsafe { buffer_data_ptr(base, element_align) };
    if element_align == 16 {
        let start = (&raw mut inline.wide).cast::<u8>();
        assert_eq!(data, start, "honor padding before the wide element");
        #[cfg(kani)]
        kani::cover!(data == start, "first padded element");
        // SAFETY: The initialized u128 field was identified above.
        assert_eq!(unsafe { *data.cast::<u128>() }, 0x1122_3344_5566_7788);
    } else {
        let start = (&raw mut inline.bytes).cast::<u8>();
        assert_eq!(data, start, "avoid padding before narrow elements");
        #[cfg(kani)]
        kani::cover!(
            element_align == 8 && data == start,
            "first unpadded element"
        );
        // SAFETY: The field has eight initialized bytes.
        assert_eq!(unsafe { *data }, 42, "read the first initialized byte");
    }
}
#[cfg(kani)]
pub(crate) fn same_dimensions(ptr: *const BufferHeader, out: (usize, usize)) -> bool {
    // SAFETY: The precondition on the read has established that this
    // optional header is valid for the duration of the call.
    unsafe { ptr.as_ref() }.map_or(out == (0, 0), |header| {
        out.0 == header.len && out.1 == header.cap
    })
}

pub(super) fn dimensions(present: bool, shared: bool, a: usize, b: usize) {
    let (len, cap) = (a.min(b), a.max(b));
    let header = if shared {
        BufferHeader::new_shared(&ABI_KANI_DESC, len, cap)
    } else {
        BufferHeader::new_local(&ABI_KANI_DESC, len, cap)
    };
    let ptr = if present {
        &raw const header
    } else {
        ptr::null()
    };
    // SAFETY: The storage remains initialized and immobile until the read ends.
    let pair = unsafe { crate::header::buffer_dimensions(ptr) };
    assert_eq!(
        pair,
        if present { (len, cap) } else { (0, 0) },
        "metadata reads preserve the dimensions supplied to the constructor"
    );
    #[cfg(kani)]
    {
        kani::cover!(!present && cap > 0, "null discards unrelated dimensions");
        kani::cover!(present && len == 0 && cap > 0, "reserved empty buffer");
        kani::cover!(present && !shared && len == usize::MAX, "full local buffer");
        kani::cover!(
            present && shared && len > u32::MAX as usize && len < cap,
            "wide shared dimensions"
        );
    }
}
