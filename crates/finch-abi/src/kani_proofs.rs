//! Bounded Kani model-checking proofs (`#[cfg(any(kani, feature = "kani-check"))]`)
//! for `finch-abi` layouts, pointer tagging, calling-convention discriminants,
//! and target contracts.
//!
//! Run with:
//! - `cargo kani -p finch-abi` (full symbolic CBMC verification)
//! - `cargo test -p finch-abi --features kani-check` (compile-checked + Miri smoke run)

use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::Ordering;

use crate::descriptor::{ExistentialBox, MethodPtr, TypeDesc, TypeFlags, WitnessTable};
use crate::header::{
    BUFFER_HEADER_SIZE, BufferHeader, CycleColor, DESC_TAG_MASK, EMPTY_BUFFER_HANDLE,
    OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, ObjHeader, RcMode, aligned_payload_offset, buffer_cap,
    buffer_data_ptr, buffer_len, is_empty_buffer_handle, pack_tagged_desc, unpack_buffered,
    unpack_cycle_color, unpack_desc_ptr,
};
use crate::status::{
    CallStatus, OUTCOME_FLAGS_OFFSET, OUTCOME_HEADER_SIZE, OUTCOME_PAYLOAD_SIZE_OFFSET,
    OUTCOME_SCOPE_ID_OFFSET, OUTCOME_STATUS_OFFSET, OutcomeHeader, REGISTER_PAYLOAD_MAX_BYTES,
    STACK_ALIGNMENT_BYTES,
};
use crate::target::{ObjectFormat, PollerKind, SupportedTarget};

#[cfg(all(feature = "kani-check", not(kani)))]
mod kani {
    #[inline]
    pub fn any<T: Default>() -> T {
        T::default()
    }

    #[inline]
    pub fn assume(_cond: bool) {}
}

static ABI_KANI_DESC: TypeDesc = TypeDesc {
    type_id: 0x4142_495F_4B41_4E49,
    size: OBJ_HEADER_SIZE + 8,
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

extern "C" fn abi_kani_method_0() -> i64 {
    10
}

extern "C" fn abi_kani_method_1() -> i64 {
    20
}

static ABI_KANI_METHODS: [MethodPtr; 2] = [
    MethodPtr(abi_kani_method_0 as *const ()),
    MethodPtr(abi_kani_method_1 as *const ()),
];

static ABI_KANI_WITNESS: WitnessTable =
    WitnessTable::from_static(&ABI_KANI_DESC, 0x7777, &ABI_KANI_METHODS);

fn cycle_color_from_bits(v: u8) -> CycleColor {
    CycleColor::from_bits(usize::from(v))
}

/// Proves lossless round-trip of `ObjHeader`'s 3-bit tagged `TypeDesc` pointer
/// across all symbolic 8-byte-aligned addresses and all 8 `(CycleColor, buffered)`
/// states, plus live `ObjHeader` provenance preservation.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub fn proof_obj_header_3bit_tag_roundtrip() {
    let raw_addr: usize = kani::any();
    let aligned = (raw_addr & DESC_TAG_MASK) == 0;
    kani::assume(aligned);
    if !aligned {
        return;
    }

    let color_bits: u8 = kani::any();
    let color = cycle_color_from_bits(color_bits);
    let buffered: bool = kani::any();

    let ptr: *const TypeDesc = core::ptr::without_provenance(raw_addr);
    let packed = pack_tagged_desc(ptr, color, buffered);

    assert_eq!(unpack_desc_ptr(packed).addr(), raw_addr);
    assert_eq!(unpack_cycle_color(packed), color);
    assert_eq!(unpack_buffered(packed), buffered);

    let hdr = ObjHeader::new_local(&ABI_KANI_DESC);
    hdr.set_cycle_color(color);
    hdr.set_buffered(buffered);
    assert_eq!(hdr.desc_ptr(), &ABI_KANI_DESC as *const TypeDesc);
    assert_eq!(hdr.cycle_color(), color);
    assert_eq!(hdr.is_buffered(), buffered);
    // SAFETY: `hdr` holds a valid static `&ABI_KANI_DESC` pointer.
    let desc = unsafe { hdr.desc() };
    assert_eq!(desc.type_id, ABI_KANI_DESC.type_id);
}

/// Proves `aligned_payload_offset` never overflows for valid `(header_size, align)`
/// pairs, always returns `>= header_size`, is an exact multiple of `align`, and adds
/// strictly less than `align` bytes of padding.
#[cfg_attr(kani, kani::proof)]
pub fn proof_aligned_payload_offset_bounds_and_alignment() {
    let align_shift: u32 = kani::any();
    let shift_ok = align_shift <= 12; // 1B ..= 4096B power-of-two alignments
    kani::assume(shift_ok);
    if !shift_ok {
        return;
    }
    let align = 1usize << align_shift;

    let header_size: usize = kani::any();
    let header_ok = header_size >= OBJ_HEADER_SIZE && header_size <= usize::MAX - (align - 1);
    kani::assume(header_ok);
    if !header_ok {
        return;
    }

    let offset = aligned_payload_offset(header_size, align);
    assert!(offset >= header_size);
    assert!(offset >= OBJ_HEADER_SIZE);
    assert_eq!(offset & (align - 1), 0);
    assert!(offset - header_size < align);

    // Also verify `BufferHeader::data_offset` preserves `>= BUFFER_HEADER_SIZE`.
    let buf_off = BufferHeader::data_offset(align);
    assert!(buf_off >= BUFFER_HEADER_SIZE);
    assert_eq!(buf_off & (align - 1), 0);
    assert!(buf_off - BUFFER_HEADER_SIZE < align);
}

/// Proves exhaustive trichotomy of `ObjHeader`'s signed `isize` count word into
/// `Local` (`> 0`), `Shared` (`< 0`), and `Dead` (`== 0`), plus `is_unique` and
/// `strong_count` invariants across every `isize`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_rc_mode_word_classification() {
    let word: isize = kani::any();
    let hdr = ObjHeader::new_local(&ABI_KANI_DESC);
    hdr.count.store(word, Ordering::Relaxed);

    let mode = hdr.mode(Ordering::Acquire);
    let is_local = hdr.is_local(Ordering::Acquire);
    let is_shared = hdr.is_shared(Ordering::Acquire);
    let mag = hdr.strong_count(Ordering::Acquire);
    let unique = hdr.is_unique();

    if word > 0 {
        assert_eq!(mode, RcMode::Local);
        assert!(is_local && !is_shared);
        assert_eq!(mag, word as usize);
        assert_eq!(unique, word == 1);
    } else if word < 0 {
        assert_eq!(mode, RcMode::Shared);
        assert!(is_shared && !is_local);
        assert_eq!(mag, word.unsigned_abs());
        assert_eq!(unique, word == -1);
    } else {
        assert_eq!(mode, RcMode::Dead);
        assert!(!is_local && !is_shared);
        assert_eq!(mag, 0);
        assert!(!unique);
    }
}

/// Proves `BufferHeader` uniqueness (`strong == 1 && foreign_borrows == 0`),
/// `foreign_borrows` pin/unpin conservation, null empty-buffer handle safety,
/// and aligned trailing data pointer arithmetic.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub fn proof_buffer_header_uniqueness_and_borrow_pinning() {
    let word: isize = kani::any();
    let word_ok = (-4..=4).contains(&word);
    kani::assume(word_ok);
    if !word_ok {
        return;
    }

    let pins: usize = kani::any();
    let pins_ok = pins <= 4;
    kani::assume(pins_ok);
    if !pins_ok {
        return;
    }

    let len: usize = kani::any();
    let cap: usize = kani::any();
    let len_ok = len <= cap && cap <= 1024;
    kani::assume(len_ok);
    if !len_ok {
        return;
    }

    let buf = BufferHeader::new_local(&ABI_KANI_DESC, len, cap);
    buf.header.count.store(word, Ordering::Relaxed);

    for i in 0..pins {
        assert_eq!(buf.acquire_foreign_borrow(), i + 1);
        assert!(!buf.is_uniquely_owned());
    }

    let expected_unique = (word == 1 || word == -1) && pins == 0;
    assert_eq!(buf.is_uniquely_owned(), expected_unique);

    for i in (0..pins).rev() {
        assert_eq!(buf.release_foreign_borrow(), i);
    }
    assert_eq!(buf.foreign_borrows.load(Ordering::Acquire), 0);
    assert_eq!(buf.is_uniquely_owned(), word == 1 || word == -1);

    // Null handle and live buffer helper invariants.
    assert!(is_empty_buffer_handle(EMPTY_BUFFER_HANDLE));
    assert!(!is_empty_buffer_handle(&buf as *const BufferHeader));

    let align_shift: u32 = kani::any();
    let align_ok = align_shift <= 4; // 1, 2, 4, 8, 16
    kani::assume(align_ok);
    if !align_ok {
        return;
    }
    let elem_align = 1usize << align_shift;

    // SAFETY: Null handle is explicitly supported by `buffer_len`, `buffer_cap`, and `buffer_data_ptr`.
    unsafe {
        assert_eq!(buffer_len(EMPTY_BUFFER_HANDLE), 0);
        assert_eq!(buffer_cap(EMPTY_BUFFER_HANDLE), 0);
        let empty_data = buffer_data_ptr(EMPTY_BUFFER_HANDLE, elem_align);
        assert!(!empty_data.is_null());
        assert_eq!(empty_data.addr() % elem_align, 0);

        assert_eq!(buffer_len(&buf as *const BufferHeader), len);
        assert_eq!(buffer_cap(&buf as *const BufferHeader), cap);
    }

    // Trailing data pointer inside a `#[repr(C)]` buffer with 16-byte aligned payload.
    #[repr(C, align(16))]
    struct AlignedInlineBuf {
        header: BufferHeader,
        _pad: [u8; 8],
        payload: [u128; 1],
    }
    let mut inline = AlignedInlineBuf {
        header: BufferHeader::new_local(&ABI_KANI_DESC, 1, 1),
        _pad: [0; 8],
        payload: [0x1122_3344_5566_7788],
    };
    let base = core::ptr::addr_of_mut!(inline).cast::<BufferHeader>();
    // SAFETY: `inline` is `#[repr(C, align(16))]` with `payload` at offset 48 (`BufferHeader::data_offset(16)`).
    unsafe {
        let data = buffer_data_ptr(base, 16);
        assert_eq!(data.addr() - base.addr(), 48);
        assert_eq!(data.addr() % 16, 0);
        assert_eq!(*data.cast::<u128>(), 0x1122_3344_5566_7788);
    }
}

/// Proves bijective encoding/decoding for `CallStatus` (`0/1/2`) and rejection
/// of all invalid `u8` discriminants (`3..=255`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_call_status_discriminant_bijection() {
    let raw: u8 = kani::any();
    match CallStatus::from_u8(raw) {
        Some(status) => {
            assert!(raw <= 2);
            assert_eq!(status.as_u8(), raw);
            let true_count = usize::from(status.is_ok())
                + usize::from(status.is_err())
                + usize::from(status.is_cancel());
            assert_eq!(true_count, 1);
            match status {
                CallStatus::Ok => assert_eq!(raw, 0),
                CallStatus::Err => assert_eq!(raw, 1),
                CallStatus::Cancel => assert_eq!(raw, 2),
            }
        }
        None => {
            assert!(raw >= 3);
        }
    }
}

/// Proves `OutcomeHeader` 16-byte size/field offsets, 16-byte payload alignment
/// invariant, and `OutcomeHeader::new` / `targeted_cancel` state invariants.
#[cfg_attr(kani, kani::proof)]
pub fn proof_outcome_header_16b_payload_alignment() {
    assert_eq!(OUTCOME_HEADER_SIZE, 16);
    assert_eq!(size_of::<OutcomeHeader>(), 16);
    assert_eq!(OUTCOME_STATUS_OFFSET, 0);
    assert_eq!(OUTCOME_FLAGS_OFFSET, 1);
    assert_eq!(OUTCOME_PAYLOAD_SIZE_OFFSET, 4);
    assert_eq!(OUTCOME_SCOPE_ID_OFFSET, 8);
    assert_eq!(OUTCOME_HEADER_SIZE % STACK_ALIGNMENT_BYTES, 0);

    let payload_size: u32 = kani::any();
    let fresh = OutcomeHeader::new(payload_size);
    assert_eq!(fresh.call_status(), Some(CallStatus::Ok));
    assert_eq!(fresh.payload_size, payload_size);
    assert_eq!(fresh.scope_id, 0);
    assert!(!fresh.is_targeted_cancel());
    assert!(!fresh.is_payload_initialized());

    let scope_id: u64 = kani::any();
    let cancel = OutcomeHeader::targeted_cancel(scope_id);
    assert_eq!(cancel.call_status(), Some(CallStatus::Cancel));
    assert_eq!(cancel.scope_id, scope_id);
    assert_eq!(cancel.payload_size, 0);
    assert!(cancel.is_targeted_cancel());
    assert!(!cancel.is_payload_initialized());

    // Any 16-byte-aligned base address plus `OUTCOME_HEADER_SIZE` remains 16-byte aligned.
    let base: usize = kani::any();
    let base_ok =
        base.is_multiple_of(STACK_ALIGNMENT_BYTES) && base <= usize::MAX - OUTCOME_HEADER_SIZE;
    kani::assume(base_ok);
    if !base_ok {
        return;
    }
    let payload_addr = base + OUTCOME_HEADER_SIZE;
    assert_eq!(payload_addr % STACK_ALIGNMENT_BYTES, 0);
}

/// Proves `ExistentialBox` 2-word ABI layout, register vs heap payload threshold
/// (`REGISTER_PAYLOAD_MAX_BYTES == 16`), and `WitnessTable::method_ptr` bounds &
/// null-pointer safety across symbolic slot indices.
#[cfg_attr(kani, kani::proof)]
pub fn proof_existential_box_inline_vs_heap_layout() {
    assert_eq!(size_of::<ExistentialBox>(), 2 * size_of::<usize>());
    assert_eq!(align_of::<ExistentialBox>(), align_of::<usize>());
    assert_eq!(REGISTER_PAYLOAD_MAX_BYTES, 16);
    assert_eq!(offset_of!(ExistentialBox, payload), 0);
    assert_eq!(offset_of!(ExistentialBox, witness), size_of::<usize>());

    // Register-return inline vs heap-outcome spill threshold partition.
    let payload_bytes: usize = kani::any();
    let fits_in_registers = payload_bytes <= REGISTER_PAYLOAD_MAX_BYTES;
    let spills_to_outcome_record = payload_bytes > REGISTER_PAYLOAD_MAX_BYTES;
    assert_ne!(fits_in_registers, spills_to_outcome_record);

    // Null existential detection for all 4 null/non-null pointer combinations.
    let payload_non_null: bool = kani::any();
    let witness_non_null: bool = kani::any();
    let mut hdr = ObjHeader::new_local(&ABI_KANI_DESC);
    let payload_ptr = if payload_non_null {
        core::ptr::addr_of_mut!(hdr)
    } else {
        core::ptr::null_mut()
    };
    let witness_ptr = if witness_non_null {
        &ABI_KANI_WITNESS as *const WitnessTable
    } else {
        core::ptr::null()
    };
    let boxed = ExistentialBox::from_parts(payload_ptr, witness_ptr);
    assert_eq!(boxed.is_null(), !(payload_non_null && witness_non_null));
    assert!(ExistentialBox::null().is_null());

    // Symbolic `WitnessTable::method_ptr` bounds check.
    let slot: usize = kani::any();
    // SAFETY: `ABI_KANI_WITNESS` references static `ABI_KANI_METHODS` of length 2.
    let looked_up = unsafe { ABI_KANI_WITNESS.method_ptr(slot) };
    if slot < 2 {
        assert_eq!(looked_up, Some(ABI_KANI_METHODS[slot].0));
    } else {
        assert_eq!(looked_up, None);
    }

    // Null `methods` table always yields `None`, even for `slot == 0`.
    let null_wt = WitnessTable {
        type_desc: &ABI_KANI_DESC,
        trait_id: 1,
        method_count: 2,
        methods: core::ptr::null(),
    };
    // SAFETY: `null_wt.methods` is null, which `method_ptr` explicitly guards.
    assert_eq!(unsafe { null_wt.method_ptr(slot) }, None);
}

/// Proves canonical triple, OS/arch metadata, object format, poller kind,
/// pointer width, and page-size consistency for every `SupportedTarget`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(32))]
pub fn proof_supported_target_triple_roundtrip() {
    let idx: usize = kani::any();
    let ok = idx < SupportedTarget::ALL.len();
    kani::assume(ok);
    if !ok {
        return;
    }

    let target = SupportedTarget::ALL[idx];
    assert_eq!(target.pointer_width_bytes(), 8);
    assert!(target.default_page_size().is_power_of_two());
    assert!(target.default_page_size() >= 4096);

    match target {
        SupportedTarget::MacOsArm64 => {
            assert_eq!(target.canonical_triple(), "aarch64-apple-darwin");
            assert_eq!(target.finch_name(), "macos-arm64");
            assert_eq!(target.finch_os(), "macOS");
            assert_eq!(target.finch_arch(), "arm64");
            assert_eq!(target.object_format(), ObjectFormat::MachO);
            assert_eq!(target.poller_kind(), PollerKind::Kqueue);
            assert_eq!(target.c_symbol_prefix(), "_");
            assert_eq!(target.default_page_size(), 16 * 1024);
        }
        SupportedTarget::LinuxArm64 => {
            assert_eq!(target.canonical_triple(), "aarch64-unknown-linux-gnu");
            assert_eq!(target.finch_name(), "linux-arm64");
            assert_eq!(target.finch_os(), "Linux");
            assert_eq!(target.finch_arch(), "arm64");
            assert_eq!(target.object_format(), ObjectFormat::Elf);
            assert_eq!(target.poller_kind(), PollerKind::Epoll);
            assert_eq!(target.c_symbol_prefix(), "");
            assert_eq!(target.default_page_size(), 4 * 1024);
        }
        SupportedTarget::LinuxX64 => {
            assert_eq!(target.canonical_triple(), "x86_64-unknown-linux-gnu");
            assert_eq!(target.finch_name(), "linux-x64");
            assert_eq!(target.finch_os(), "Linux");
            assert_eq!(target.finch_arch(), "x64");
            assert_eq!(target.object_format(), ObjectFormat::Elf);
            assert_eq!(target.poller_kind(), PollerKind::Epoll);
            assert_eq!(target.c_symbol_prefix(), "");
            assert_eq!(target.default_page_size(), 4 * 1024);
        }
    }

    // Also prove `TypeDesc` alignment guarantee for 3 low tag bits.
    assert!(align_of::<TypeDesc>() >= OBJ_HEADER_ALIGN);
    assert_eq!(align_of::<TypeDesc>() & DESC_TAG_MASK, 0);
}

/// Proves `TypeFlags` bitfield algebra and predicate consistency across all `u32`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_type_flags_bitfield_predicates() {
    let a_bits: u32 = kani::any();
    let b_bits: u32 = kani::any();
    let a = TypeFlags::from_bits(a_bits);
    let b = TypeFlags::from_bits(b_bits);

    let combined = a.union(b);
    assert_eq!(combined, a | b);
    assert!(combined.contains(a));
    assert!(combined.contains(b));
    assert_eq!((a & b).bits(), a_bits & b_bits);

    assert_eq!(
        a.is_shareable(),
        (a_bits & TypeFlags::SHAREABLE.bits()) != 0
    );
    assert_eq!(a.can_cycle(), (a_bits & TypeFlags::CAN_CYCLE.bits()) != 0);
    assert_eq!(
        a.reaches_cycle(),
        (a_bits & TypeFlags::REACHES_CYCLE.bits()) != 0
    );
    assert_eq!(
        a.is_variable_size(),
        (a_bits & TypeFlags::VARIABLE_SIZE.bits()) != 0
    );
    assert_eq!(a.is_class(), (a_bits & TypeFlags::IS_CLASS.bits()) != 0);
    assert_eq!(a.is_actor(), (a_bits & TypeFlags::IS_ACTOR.bits()) != 0);
    assert_eq!(a.has_drop(), (a_bits & TypeFlags::HAS_DROP.bits()) != 0);
}

/// Executes all `finch-abi` Kani harnesses on default inputs for compile-time
/// type checking, Clippy linting, and Miri smoke verification under `--features kani-check`.
#[cfg(all(feature = "kani-check", not(kani)))]
pub fn run_all_kani_smoke_proofs() {
    proof_obj_header_3bit_tag_roundtrip();
    proof_aligned_payload_offset_bounds_and_alignment();
    proof_rc_mode_word_classification();
    proof_buffer_header_uniqueness_and_borrow_pinning();
    proof_call_status_discriminant_bijection();
    proof_outcome_header_16b_payload_alignment();
    proof_existential_box_inline_vs_heap_layout();
    proof_supported_target_triple_roundtrip();
    proof_type_flags_bitfield_predicates();
}

#[cfg(all(test, feature = "kani-check", not(kani)))]
mod smoke_tests {
    use super::run_all_kani_smoke_proofs;

    #[test]
    fn kani_check_smoke_proofs_pass() {
        run_all_kani_smoke_proofs();
    }
}
