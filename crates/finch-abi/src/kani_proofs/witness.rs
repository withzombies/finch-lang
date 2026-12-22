//! Check the fixed 64-bit dispatch layout and all slot values on static
//! two-method storage, including shorter prefixes and a shifted slice.
use super::{ABI_KANI_DESC, ABI_KANI_METHODS};
use crate::descriptor::{MethodPtr, WitnessTable};
use core::mem::{align_of, offset_of, size_of};

pub(super) fn lookup(selection: u8, slot: usize, trait_id: u64) {
    assert_eq!(size_of::<MethodPtr>(), size_of::<*const ()>());
    assert_eq!(align_of::<MethodPtr>(), align_of::<*const ()>());
    assert_eq!(size_of::<WitnessTable>(), 32);
    assert_eq!(align_of::<WitnessTable>(), 8);
    assert_eq!(offset_of!(WitnessTable, type_desc), 0);
    assert_eq!(offset_of!(WitnessTable, trait_id), 8);
    assert_eq!(offset_of!(WitnessTable, method_count), 16);
    assert_eq!(offset_of!(WitnessTable, methods), 24);

    static NULL_SLOT: [MethodPtr; 1] = [MethodPtr(core::ptr::null())];
    let case = selection % 6;
    let (methods, count) = match case {
        0 => (&ABI_KANI_METHODS[..0], 0),
        1 => (&ABI_KANI_METHODS[..1], 1),
        2 => (&ABI_KANI_METHODS[..], 2),
        3 => (&ABI_KANI_METHODS[1..], 1),
        4 => (&NULL_SLOT[..], 1),
        _ => (&ABI_KANI_METHODS[2..], 0),
    };
    let table = WitnessTable::from_static(&ABI_KANI_DESC, trait_id, methods);
    assert_eq!(
        table.type_desc, &raw const ABI_KANI_DESC,
        "keep the concrete descriptor"
    );
    assert_eq!(table.trait_id, trait_id, "preserve the full trait identity");
    assert_eq!(
        table.method_count, count,
        "count methods in the supplied slice"
    );
    assert_eq!(
        table.methods.cast::<MethodPtr>(),
        methods.as_ptr(),
        "preserve the slice base"
    );

    // Compare against the original stored addresses. Reifying a function
    // pointer again can produce a different address, including under Miri.
    let expected = match (case, slot) {
        (1 | 2, 0) => Some(ABI_KANI_METHODS[0].0),
        (2, 1) | (3, 0) => Some(ABI_KANI_METHODS[1].0),
        (4, 0) => Some(core::ptr::null()),
        _ => None,
    };
    // SAFETY: Each selected slice comes from the immutable static array.
    // The transparent MethodPtr layout and constructor fields are checked above.
    let actual = unsafe { table.method_ptr(slot) };
    assert_eq!(
        actual, expected,
        "return only the method in the requested slot"
    );

    let null_table = WitnessTable {
        method_count: trait_id as usize,
        methods: core::ptr::null(),
        ..table
    };
    // SAFETY: A null methods pointer is the documented sentinel at any count.
    let missing = unsafe { null_table.method_ptr(slot) };
    assert_eq!(missing, None, "a null table has no readable method");
    #[cfg(kani)]
    {
        kani::cover!(
            case == 0 && slot == 0 && actual.is_none(),
            "empty static prefix"
        );
        kani::cover!(
            case == 1 && slot == 1 && actual.is_none(),
            "outside the declared prefix"
        );
        kani::cover!(case == 2 && slot == 0 && actual.is_some(), "first method");
        kani::cover!(case == 2 && slot == 1 && actual.is_some(), "last method");
        kani::cover!(
            case == 2 && slot == 2 && actual.is_none(),
            "one past the array"
        );
        kani::cover!(case == 3 && slot == 0 && actual.is_some(), "shifted base");
        kani::cover!(
            case == 2 && slot == usize::MAX && actual.is_none(),
            "maximum index"
        );
        kani::cover!(
            slot == 0 && null_table.method_count == usize::MAX && missing.is_none(),
            "absent storage bypasses even a nonrepresentable count"
        );
        kani::cover!(
            case == 4 && slot == 0 && actual == Some(core::ptr::null()),
            "stored null method"
        );
        kani::cover!(
            case == 5 && slot == 0 && actual.is_none(),
            "empty slice at one past the array"
        );
    }
}
