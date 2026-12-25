//! Bounded Kani model-checking proofs (`#[cfg(any(kani, feature = "kani-check"))]`)
//! for `finch-abi` layouts, pointer tagging, calling-convention discriminants,
//! and target contracts.
//!
//! Run with:
//! - `cargo kani -p finch-abi -Z function-contracts -Z mem-predicates` (full symbolic CBMC verification)
//! - `cargo test -p finch-abi --features kani-check` (compile-checked + Miri smoke run)

use core::mem::{align_of, offset_of, size_of};

pub(crate) mod headers;
mod witness;

use crate::descriptor::{ExistentialBox, MethodPtr, TypeDesc, TypeFlags, WitnessTable};
use crate::header::{DESC_TAG_MASK, OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, ObjHeader};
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

/// Every aligned descriptor address, old and new tag pair, and signed count.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub fn proof_obj_header_3bit_tag_roundtrip() {
    #[cfg(kani)]
    headers::tags(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for before in 0..8 {
        for after in 0..8 {
            headers::tags(0x2000 + before, after, -2);
            headers::tags(0x2008 + before, after, 2);
        }
    }
}

/// Every valid, representable offset for a nonzero power-of-two alignment.
#[cfg_attr(kani, kani::proof)]
pub fn proof_aligned_payload_offset_bounds_and_alignment() {
    #[cfg(kani)]
    headers::offsets(kani::any(), kani::any());
    #[cfg(not(kani))]
    for shift in 0..usize::BITS {
        for header in [0, 1, OBJ_HEADER_SIZE, usize::MAX] {
            headers::offsets(header, shift);
        }
    }
}

/// Both initial modes, then every signed reference count including the dead state.
#[cfg_attr(kani, kani::proof)]
pub fn proof_rc_mode_word_classification() {
    #[cfg(kani)]
    headers::modes(kani::any(), kani::any());
    #[cfg(not(kani))]
    for word in [isize::MIN, -2, -1, 0, 1, 2, isize::MAX] {
        headers::modes(word, word < 0);
    }
}

/// Full-width ownership, foreign pin and length metadata, plus empty handles
/// and live trailing storage with and without padding.
// Pin adjustments retry on a competing atomic update. The single-threaded
// model has no competitor. Keep unwinding assertions enabled for this bound.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub fn proof_buffer_header_uniqueness_and_borrow_pinning() {
    #[cfg(kani)]
    headers::pins(
        kani::any(),
        kani::any(),
        kani::any(),
        kani::any(),
        kani::any(),
        kani::any(),
    );
    #[cfg(not(kani))]
    for (word, pins, shift) in [
        (1, 0, 0),
        (-1, 1, 3),
        (2, 2, 4),
        (0, usize::MAX, 63),
        (isize::MIN, 0, 1),
    ] {
        headers::pins(word, pins, word < 0, 3, usize::MAX, shift);
    }
}

/// A null handle is empty. Nonempty handles preserve the requested size
/// and the allocator's independent capacity, including values above 32 bits.
#[cfg_attr(kani, kani::proof_for_contract(crate::header::buffer_dimensions))]
pub fn proof_buffer_dimensions() {
    #[cfg(kani)]
    headers::dimensions(kani::any(), kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for shared in [false, true] {
        headers::dimensions(false, shared, 1, 3);
        headers::dimensions(true, shared, 0, 0);
        headers::dimensions(true, shared, 1, usize::MAX);
        headers::dimensions(true, shared, 5, 5);
    }
}

/// Proves bijective encoding/decoding for `CallStatus` (`0/1/2`) and rejection
/// of all invalid `u8` discriminants (`3..=255`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_call_status_discriminant_bijection() {
    let raw: u8 = kani::any();
    let decoded = CallStatus::from_u8(raw);
    match decoded {
        Some(status) => {
            assert!(raw <= 2);
            assert_eq!(status.as_u8(), raw);
            assert_eq!(
                status.is_ok(),
                raw == 0,
                "report success only for status zero"
            );
            assert_eq!(
                status.is_err(),
                raw == 1,
                "report errors only for status one"
            );
            assert_eq!(
                status.is_cancel(),
                raw == 2,
                "report cancellation only for status two"
            );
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
    #[cfg(kani)]
    {
        kani::cover!(decoded == Some(CallStatus::Ok), "normal return");
        kani::cover!(decoded == Some(CallStatus::Err), "propagated error");
        kani::cover!(decoded == Some(CallStatus::Cancel), "cancellation");
        kani::cover!(raw == 3 && decoded.is_none(), "first invalid discriminant");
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
    assert_eq!(offset_of!(OutcomeHeader, reserved), 2);
    assert_eq!(OUTCOME_PAYLOAD_SIZE_OFFSET, 4);
    assert_eq!(OUTCOME_SCOPE_ID_OFFSET, 8);
    assert_eq!(OUTCOME_HEADER_SIZE % STACK_ALIGNMENT_BYTES, 0);

    let payload_size: u32 = kani::any();
    let fresh = OutcomeHeader::new(payload_size);
    assert_eq!(fresh.call_status(), Some(CallStatus::Ok));
    assert_eq!(fresh.flags, 0);
    assert_eq!(fresh.reserved, 0);
    assert_eq!(fresh.payload_size, payload_size);
    assert_eq!(fresh.scope_id, 0);
    assert!(!fresh.is_targeted_cancel());
    assert!(!fresh.is_payload_initialized());

    let scope_id: u64 = kani::any();
    let cancel = OutcomeHeader::targeted_cancel(scope_id);
    assert_eq!(cancel.call_status(), Some(CallStatus::Cancel));
    assert_eq!(cancel.flags, 1);
    assert_eq!(cancel.reserved, 0);
    assert_eq!(cancel.scope_id, scope_id);
    assert_eq!(cancel.payload_size, 0);
    assert!(cancel.is_targeted_cancel());
    assert!(!cancel.is_payload_initialized());

    // A received header can contain any status byte and flag combination.
    let raw = OutcomeHeader {
        status: kani::any(),
        flags: kani::any(),
        ..fresh
    };
    let expected = match raw.status {
        0 => Some(CallStatus::Ok),
        1 => Some(CallStatus::Err),
        2 => Some(CallStatus::Cancel),
        _ => None,
    };
    assert_eq!(raw.call_status(), expected, "decode the header status byte");
    assert_eq!(
        raw.is_targeted_cancel(),
        raw.status == 2 && raw.flags & 1 != 0,
        "targeted cancellation requires both status and flag"
    );
    assert_eq!(
        raw.is_payload_initialized(),
        raw.flags & 2 != 0,
        "only the payload flag marks an initialized value"
    );
    #[cfg(kani)]
    {
        kani::cover!(raw.status == 2 && raw.flags == 0, "ordinary cancellation");
        kani::cover!(
            raw.is_targeted_cancel() && raw.flags == 1,
            "targeted cancellation"
        );
        kani::cover!(
            raw.status == 1 && raw.is_payload_initialized(),
            "initialized error payload"
        );
        kani::cover!(
            raw.status == 0 && raw.flags == 1 && !raw.is_targeted_cancel(),
            "stray flag on success"
        );
    }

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

/// The two words occupy exactly the ABI register payload limit. The code
/// generator makes the register placement decision. Check both stored
/// pointers independently, including partially initialized sentinels.
#[cfg_attr(kani, kani::proof)]
pub fn proof_existential_box_inline_vs_heap_layout() {
    assert_eq!(size_of::<ExistentialBox>(), 2 * size_of::<usize>());
    assert_eq!(align_of::<ExistentialBox>(), align_of::<usize>());
    assert_eq!(REGISTER_PAYLOAD_MAX_BYTES, 16);
    assert_eq!(offset_of!(ExistentialBox, payload), 0);
    assert_eq!(offset_of!(ExistentialBox, witness), size_of::<usize>());

    assert_eq!(size_of::<ExistentialBox>(), REGISTER_PAYLOAD_MAX_BYTES);
    assert_eq!(ABI_KANI_WITNESS.type_desc, &raw const ABI_KANI_DESC);
    assert_eq!(ABI_KANI_WITNESS.trait_id, 0x7777);
    assert_eq!(ABI_KANI_WITNESS.method_count, 2);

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
    assert_eq!(
        boxed.payload, payload_ptr,
        "retain the supplied payload pointer"
    );
    assert_eq!(
        boxed.witness, witness_ptr,
        "retain the supplied witness pointer"
    );
    assert_eq!(boxed.is_null(), !(payload_non_null && witness_non_null));
    let empty = ExistentialBox::null();
    assert!(empty.is_null() && empty.payload.is_null() && empty.witness.is_null());

    #[cfg(kani)]
    {
        kani::cover!(!boxed.is_null(), "a live payload and witness");
        kani::cover!(!payload_non_null && !witness_non_null, "empty sentinel");
        kani::cover!(
            payload_non_null && !witness_non_null,
            "missing witness only"
        );
        kani::cover!(
            !payload_non_null && witness_non_null,
            "missing payload only"
        );
    }
}

/// Reads exact method addresses from bounded immutable static tables.
/// This checks the representation and lookup, including invalid slots.
/// The unsafe Sync contracts also require an API and caller audit.
#[cfg_attr(kani, kani::proof)]
pub fn proof_witness_table_read_only_lookup() {
    #[cfg(kani)]
    witness::lookup(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for selection in 0..6 {
        for slot in [0, 1, 2, usize::MAX] {
            witness::lookup(selection, slot, u64::MAX);
        }
    }
}

/// Proves canonical triple, OS/arch metadata, object format, poller kind,
/// pointer width, and page-size consistency for every `SupportedTarget`.
/// The native target tests round-trip the strings through the full parser.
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
    let expected = [
        SupportedTarget::MacOsArm64,
        SupportedTarget::LinuxArm64,
        SupportedTarget::LinuxX64,
    ];
    assert_eq!(
        target, expected[idx],
        "enumerate each supported target once in ABI order"
    );
    #[cfg(kani)]
    {
        kani::cover!(target == SupportedTarget::MacOsArm64, "Apple arm64");
        kani::cover!(target == SupportedTarget::LinuxArm64, "Linux arm64");
        kani::cover!(target == SupportedTarget::LinuxX64, "Linux x64");
    }
    // Exercise the same classification table as parse_triple, once with
    // Finch names and once with the CPU and OS from each toolchain triple.
    let (os, triple_os, cpu) = match target {
        SupportedTarget::MacOsArm64 => ("macos", "darwin", "aarch64"),
        SupportedTarget::LinuxArm64 => ("linux", "linux", "aarch64"),
        SupportedTarget::LinuxX64 => ("linux", "linux", "x86_64"),
    };
    let short = SupportedTarget::normalized_platform(os, target.finch_arch());
    let triple = SupportedTarget::normalized_platform(triple_os, cpu);
    assert!(
        short == Ok(target) && triple == Ok(target),
        "resolve name and toolchain pair to the same target"
    );
    assert!(
        SupportedTarget::normalized_platform("macos", "x64").is_err(),
        "exclude unsupported macOS processors"
    );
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

/// Descriptor flags are serialized as a u32. Check the bit positions
/// independently of the constants used by the readers, including unknown bits.
#[cfg_attr(kani, kani::proof)]
pub fn proof_type_flags_bitfield_predicates() {
    let bits: u32 = kani::any();
    let mask: u32 = kani::any();
    let flags = TypeFlags::from_bits(bits);
    let requested = TypeFlags::from_bits(mask);
    assert_eq!(flags.0, bits, "preserve every raw bit");
    assert_eq!(flags.bits(), bits);
    assert_eq!(TypeFlags::empty().bits(), 0);
    assert_eq!(
        flags.contains(requested),
        mask & !bits == 0,
        "contain every requested flag"
    );
    assert_eq!(
        flags.union(requested).bits(),
        bits | mask,
        "preserve both sets in a union"
    );
    assert_eq!((flags | requested).bits(), bits | mask);
    assert_eq!((flags & requested).bits(), bits & mask);
    let mut updated = flags;
    updated |= requested;
    assert_eq!(
        updated.bits(),
        bits | mask,
        "adding flags preserves previous bits"
    );

    assert_eq!(flags.is_shareable(), bits & 1 != 0, "shareable bit");
    assert_eq!(flags.can_cycle(), bits & 2 != 0, "cycle membership bit");
    assert_eq!(flags.reaches_cycle(), bits & 4 != 0, "transitive cycle bit");
    assert_eq!(flags.is_variable_size(), bits & 8 != 0, "variable size bit");
    assert_eq!(flags.is_class(), bits & 16 != 0, "class bit");
    assert_eq!(flags.has_drop(), bits & 32 != 0, "drop hook bit");
    assert_eq!(
        flags.is_actor(),
        bits & 64 != 0,
        "actor bit is distinct from class identity"
    );
    assert_eq!(
        flags.is_mutex(),
        bits & 128 != 0,
        "mutex bit is distinct from actor identity"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            flags.reaches_cycle() && !flags.can_cycle(),
            "transitive cycle only"
        );
        kani::cover!(
            flags.is_actor() && !flags.is_class(),
            "actor without class bit"
        );
        kani::cover!(
            bits & mask != 0 && !flags.contains(requested),
            "partial match"
        );
        kani::cover!(
            bits == 1 << 31 && mask == 1 && updated.is_shareable(),
            "retain an unknown high bit"
        );
    }
}

/// Executes all `finch-abi` Kani harnesses on default inputs for compile-time
/// type checking, Clippy linting, and Miri smoke verification under `--features kani-check`.
#[cfg(all(feature = "kani-check", not(kani)))]
pub fn run_all_kani_smoke_proofs() {
    proof_obj_header_3bit_tag_roundtrip();
    proof_aligned_payload_offset_bounds_and_alignment();
    proof_rc_mode_word_classification();
    proof_buffer_header_uniqueness_and_borrow_pinning();
    proof_buffer_dimensions();
    proof_call_status_discriminant_bijection();
    proof_outcome_header_16b_payload_alignment();
    proof_existential_box_inline_vs_heap_layout();
    proof_witness_table_read_only_lookup();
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
