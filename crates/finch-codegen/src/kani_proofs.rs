//! Bounded checks of the layout operations used in native code generation.
//! Native tests in `layout.rs` additionally drive MIR construction, target
//! signatures, type lookup and the layout cache. Those tests exercise the
//! wiring that is outside these proofs.

use crate::abi::{FuncAbiMode, call_mode, outcome_layout};
use crate::layout::{Packing, TaggedUnion, align_up, checked_align_up};

#[cfg(all(feature = "kani-check", not(kani)))]
mod kani {
    pub fn any<T: Default>() -> T {
        T::default()
    }
}

fn alignment() -> usize {
    1 << (kani::any::<u8>() % 5)
}

/// Every representable power of two, including the high bit. Callers in
/// struct and enum packing still have to satisfy the same precondition.
#[cfg_attr(kani, kani::proof_for_contract(align_up))]
pub fn proof_native_alignment() {
    let offset = kani::any::<usize>();
    let align = 1usize << (kani::any::<u8>() as u32 % usize::BITS);
    let rounded = align_up(offset, align);
    assert!(rounded >= offset);
    #[cfg(kani)]
    {
        kani::cover!(
            offset == 1 && align == 1 << (usize::BITS - 1),
            "largest alignment"
        );
        kani::cover!(
            offset == usize::MAX && rounded == offset,
            "one-byte alignment"
        );
        kani::cover!(align == 16 && rounded > offset, "insert padding");
        kani::cover!(align == 8 && rounded == offset && offset != 0, "no padding");
    }
}

/// Prove exact rounding on the valid domain, and rejection by the checked
/// operation for an invalid alignment or an unrepresentable result.
#[cfg_attr(kani, kani::proof)]
pub fn proof_align_up_invariants_and_overflow_behavior() {
    let offset = kani::any::<usize>();
    let align = alignment();
    if offset <= usize::MAX - (align - 1) {
        let rounded = align_up(offset, align);
        assert!(rounded >= offset && rounded - offset < align);
        assert_eq!(rounded % align, 0);
        assert_eq!(align_up(rounded, align), rounded);
        assert!(
            checked_align_up(offset, align) == Some(rounded),
            "representable offset was rounded incorrectly"
        );
    } else {
        assert!(
            checked_align_up(offset, align).is_none(),
            "unrepresentable offset was accepted"
        );
    }
    let invalid = kani::any::<usize>();
    if !invalid.is_power_of_two() {
        assert!(
            checked_align_up(offset, invalid).is_none(),
            "invalid alignment was accepted"
        );
    }
    #[cfg(kani)]
    {
        kani::cover!(align == 16 && offset == usize::MAX - 15);
        kani::cover!(align == 16 && offset == usize::MAX - 14);
        kani::cover!(invalid > 3 && !invalid.is_power_of_two());
    }
}

// Use divisibility and distance as an independent oracle. The production
// code rounds with a mask. Any larger multiple would insert extra padding.
fn check_offset(end: usize, start: usize, align: usize) {
    assert!(start >= end, "a field overlaps its predecessor");
    assert!(
        start.is_multiple_of(align),
        "a field starts at a misaligned address"
    );
    assert!(start - end < align, "a field skips a usable aligned offset");
}

fn check_stride(end: usize, stride: usize, align: usize) {
    assert!(stride >= end, "aggregate stride truncates a payload");
    assert!(
        stride.is_multiple_of(align),
        "array stride misaligns the next element"
    );
    assert!(stride - end < align, "aggregate has excess tail padding");
}

/// Two and three fields, each up to `u32::MAX` bytes, independently aligned
/// to 1, 2, 4, 8 or 16 bytes. This includes zero-sized fields.
#[cfg_attr(kani, kani::proof)]
pub fn proof_struct_packing_two_and_three_fields() {
    let (s0, s1, s2) = (bytes(), bytes(), bytes());
    let (a0, a1, a2) = (alignment(), alignment(), alignment());
    let mut fields = Packing::at(0);
    let first = fields.place(s0, a0);
    let second = fields.place(s1, a1);
    check_offset(0, first, a0);
    check_offset(first + s0, second, a1);
    let pair_align = a0.max(a1);
    assert!(fields.align == pair_align, "pair dropped a field alignment");
    check_stride(second + s1, fields.size(), pair_align);

    let third = fields.place(s2, a2);
    check_offset(second + s1, third, a2);
    let max_align = pair_align.max(a2);
    assert!(
        fields.align == max_align,
        "record dropped a field alignment"
    );
    check_stride(third + s2, fields.size(), max_align);
    #[cfg(kani)]
    {
        kani::cover!(s0 == 1 && a1 == 16 && second == 16);
        kani::cover!(s1 == 0 && second == third && s2 > 0);
        kani::cover!(a0 == 16 && a2 == 1 && fields.size() > third + s2);
    }
}

fn bytes() -> usize {
    kani::any::<u32>() as usize
}

/// A u32 tag, an empty case and two competing cases. One carries two
/// fields and the other carries one. The largest need not come last.
#[cfg_attr(kani, kani::proof)]
pub fn proof_tagged_enum_layout_invariants() {
    let (s0, s1, s2) = (bytes(), bytes(), bytes());
    let (a0, a1, a2) = (alignment(), alignment(), alignment());
    let payload_align = a0.max(a1).max(a2);
    let mut union = TaggedUnion::new(payload_align);
    let start = union.payload_offset;
    assert!(start >= 4, "enum payload overlaps the tag");
    check_offset(4, start, payload_align);
    assert!(
        union.align == 4.max(payload_align),
        "enum lost tag or payload alignment"
    );

    let mut pair = Packing::at(start);
    let first = pair.place(s0, a0);
    let second = pair.place(s1, a1);
    assert_eq!(first, start);
    check_offset(first + s0, second, a1);
    let pair_end = second + s1;
    assert!(
        union.add_variant(Some(pair)) == pair_end,
        "enum pair has an incorrect end"
    );

    let mut single = Packing::at(start);
    assert_eq!(single.place(s2, a2), start);
    let single_end = start + s2;
    assert!(
        union.add_variant(Some(single)) == single_end,
        "enum single has an incorrect end"
    );
    assert!(
        union.add_variant(None) == 4,
        "empty case extends beyond the tag"
    );
    check_stride(pair_end.max(single_end), union.size(), union.align);
    #[cfg(kani)]
    {
        kani::cover!(a2 == 16 && pair_end > single_end);
        kani::cover!(a0 == 16 && single_end > pair_end);
        kani::cover!(a0 == 1 && a1 == 1 && a2 == 1 && union.align == 4);
        kani::cover!(s0 == 0 && s1 == 0 && s2 == 0 && start > 4);
    }
}

/// Check the calling convention independently of the concrete MIR builder.
/// Either effect requires the status return. The header must have room
/// for whichever payload wins even when the other side is empty.
#[cfg_attr(kani, kani::proof)]
pub fn proof_three_exit_outcome_header_layout() {
    let cancellable = kani::any::<bool>();
    let fallible = kani::any::<bool>();
    let expected = match (cancellable, fallible) {
        (false, false) => FuncAbiMode::Direct,
        _ => FuncAbiMode::ThreeExit,
    };
    assert!(
        call_mode(cancellable, fallible) == expected,
        "wrong call mode for the possible exits"
    );
    let ok = bytes();
    let err = if fallible { bytes() } else { 0 };
    let (capacity, stride) = outcome_layout(ok, err);
    assert!(capacity >= ok, "outcome truncates the success value");
    assert!(capacity >= err, "outcome truncates the error value");
    assert!(
        capacity == ok || capacity == err,
        "outcome stores both payloads"
    );
    assert_eq!(finch_abi::OUTCOME_HEADER_SIZE, 16);
    check_stride(16 + capacity, stride, 16);
    #[cfg(kani)]
    {
        kani::cover!(!cancellable && !fallible);
        kani::cover!(cancellable && !fallible && ok == 0 && stride == 16);
        kani::cover!(!cancellable && fallible && err > ok);
        kani::cover!(cancellable && fallible && ok > err && err > 0);
        kani::cover!(err == ok && ok == 17 && stride == 48);
    }
}

/// The wire format has status, flags and two reserved bytes, the u32
/// capacity, then the u64 scope. The capacity always stays with the
/// allocation. The payload, if present, must fit *both* records.
#[cfg(any(kani, test))]
pub(crate) fn preserves_outcome_capacity(
    ranges: &[core::ops::Range<usize>; 2],
    error: Option<usize>,
    capacity: usize,
) -> bool {
    let [head, tail] = ranges;
    if head.start != 0 || head.end != 4 || tail.start != 8 || tail.end < 16 {
        return false;
    }
    let bytes = tail.end - 16;
    match error {
        None => bytes == 0,
        Some(len) => bytes <= len && bytes <= capacity && (bytes == len || bytes == capacity),
    }
}

#[cfg_attr(kani, kani::proof_for_contract(crate::abi::forwarded_ranges))]
pub fn proof_forwarded_outcome_contract() {
    let capacity = kani::any::<u32>() as usize;
    let error = kani::any::<bool>().then(kani::any::<usize>);
    let [first, last] = crate::abi::forwarded_ranges(error, capacity);
    assert!(first.end <= last.start);
    #[cfg(kani)]
    {
        kani::cover!(
            capacity == 8 && error.is_none(),
            "interruption reaches a smaller caller"
        );
        kani::cover!(error == Some(8) && capacity == 8, "the entire error fits");
        kani::cover!(error == Some(0) && capacity > 0, "zero sized error");
        kani::cover!(error == Some(24) && capacity == 8, "caller limits the copy");
        kani::cover!(
            capacity == u32::MAX as usize && error == Some(usize::MAX),
            "largest capacity"
        );
    }
}

/// Check one arbitrary byte under independently chosen return sizes.
/// Exercise the real caller layout and classify each byte by its role.
#[cfg_attr(kani, kani::proof)]
pub fn proof_forwarded_outcome_bytes() {
    let ok = kani::any::<u32>() as usize;
    let child_ok = kani::any::<u32>() as usize;
    let err = kani::any::<u32>() as usize;
    let cancel = kani::any::<bool>();
    let (caller, _) = outcome_layout(ok, err);
    let (callee, _) = outcome_layout(child_ok, err);
    let offset = kani::any::<usize>();
    let [head, tail] = crate::abi::forwarded_ranges((!cancel).then_some(err), caller);
    let copied = head.contains(&offset) || tail.contains(&offset);
    let expected = match offset {
        0..=3 | 8..=15 => true,
        4..=7 => false,
        _ => !cancel && offset - 16 < err,
    };
    assert!(
        copied == expected,
        "only exit metadata and active error bytes travel"
    );
    assert!(!copied || (offset < 16 + caller && offset < 16 + callee));
    #[cfg(kani)]
    {
        kani::cover!(
            caller == 8 && callee == 24 && !cancel && offset == 4 && !copied,
            "keep capacity on error"
        );
        kani::cover!(
            caller == 8 && callee == 24 && cancel && offset == 7 && !copied,
            "keep capacity on cancellation"
        );
        kani::cover!(
            caller > callee && offset == 16 && copied,
            "error flows to a wider caller"
        );
        kani::cover!(
            cancel && offset == 15 && copied,
            "copy the entire target scope"
        );
        kani::cover!(
            cancel && err > 0 && offset == 16 && !copied,
            "cancel skips error bytes"
        );
    }
}

#[cfg(test)]
mod smoke {
    use super::*;

    #[test]
    fn forwarding_preserves_all_four_capacity_bytes() {
        for capacity in [0, 8, 24, u32::MAX as usize] {
            for error in [None, Some(0), Some(8), Some(24), Some(usize::MAX)] {
                let plan = crate::abi::forwarded_ranges(error, capacity);
                assert!(preserves_outcome_capacity(&plan, error, capacity));
            }
        }
    }

    #[test]
    fn kani_smoke_check() {
        proof_native_alignment();
        proof_align_up_invariants_and_overflow_behavior();
        proof_struct_packing_two_and_three_fields();
        proof_tagged_enum_layout_invariants();
        proof_three_exit_outcome_header_layout();
        proof_forwarded_outcome_contract();
        proof_forwarded_outcome_bytes();
    }
}
