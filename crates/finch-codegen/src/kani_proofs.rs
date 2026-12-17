//! Bounded Kani model-checking proofs for `finch-codegen` ABI & memory layout
//! invariants (`layout.rs`, `abi.rs`).
//!
//! Run with `cargo kani -p finch-codegen` when `cargo-kani` is installed, or
//! compile- and smoke-check via `cargo test -p finch-codegen --features kani-check`.

use finch_abi::{OUTCOME_HEADER_SIZE, SupportedTarget};
use finch_diagnostics::Span;
use finch_mir::{EnumVariantDef, FieldDef, FuncId, MirBuilder, MirModule, MirType};

use crate::abi::{FuncAbiMode, compute_func_abi};
use crate::layout::{LayoutCache, align_up, checked_align_up};

#[cfg(all(feature = "kani-check", not(kani)))]
mod kani {
    pub trait Arbitrary: Sized {
        fn any() -> Self;
    }

    impl Arbitrary for u8 {
        fn any() -> Self {
            0
        }
    }

    impl Arbitrary for usize {
        fn any() -> Self {
            0
        }
    }

    pub fn any<T: Arbitrary>() -> T {
        T::any()
    }

    pub fn assume(cond: bool) {
        let _ = cond;
    }
}

fn pow2_align(selector: u8) -> usize {
    match selector % 5 {
        0 => 1,
        1 => 2,
        2 => 4,
        3 => 8,
        _ => 16,
    }
}

fn symbolic_scalar_mir_type(selector: u8) -> MirType {
    match selector % 6 {
        0 => MirType::Void,
        1 => MirType::Bool,
        2 => MirType::Int {
            bits: 16,
            signed: true,
        },
        3 => MirType::i32(),
        4 => MirType::i64(),
        _ => MirType::Float64,
    }
}

/// Proves `align_up(offset, align)` and `checked_align_up(offset, align)`
/// invariants across all power-of-two alignments (`1, 2, 4, 8, 16`) and
/// arbitrary `usize` offsets, including exact non-overflow vs overflow boundaries.
#[cfg_attr(kani, kani::proof)]
pub fn proof_align_up_invariants_and_overflow_behavior() {
    let align_sel: u8 = kani::any();
    let align = pow2_align(align_sel);
    let offset: usize = kani::any();

    let mask = align - 1;
    let max_no_overflow = usize::MAX - mask;

    if offset <= max_no_overflow {
        let aligned = align_up(offset, align);
        assert!(aligned >= offset);
        assert!(aligned - offset < align);
        assert_eq!(aligned % align, 0);
        // Idempotency: aligning an already-aligned offset is a no-op.
        assert_eq!(align_up(aligned, align), aligned);
        // Exact agreement with `checked_align_up`.
        assert_eq!(checked_align_up(offset, align), Some(aligned));
    } else {
        // Overflow boundary: `checked_align_up` cleanly reports `None`.
        assert_eq!(checked_align_up(offset, align), None);
    }

    // Non-power-of-two alignments are rejected by `checked_align_up`.
    assert_eq!(checked_align_up(offset, 0), None);
    assert_eq!(checked_align_up(offset, 3), None);
}

/// Proves multi-field struct packing invariants for symbolic 2- and 3-field
/// structs with arbitrary valid field sizes and power-of-two alignments
/// (`1, 2, 4, 8, 16`), plus concrete `LayoutCache::struct_layout` packing.
#[cfg_attr(kani, kani::proof)]
pub fn proof_struct_packing_two_and_three_fields() {
    let s0: usize = kani::any();
    let s1: usize = kani::any();
    let s2: usize = kani::any();
    kani::assume(s0 <= 1024);
    kani::assume(s1 <= 1024);
    kani::assume(s2 <= 1024);

    let a0 = pow2_align(kani::any());
    let a1 = pow2_align(kani::any());
    let a2 = pow2_align(kani::any());

    // 2-field struct packing
    let off0_2 = align_up(0, a0);
    let off1_2 = align_up(off0_2 + s0, a1);
    let align_2 = a0.max(a1);
    let total_2 = align_up(off1_2 + s1, align_2);

    assert_eq!(off0_2 % a0, 0);
    assert_eq!(off1_2 % a1, 0);
    assert!(off0_2 + s0 <= off1_2);
    assert!(off1_2 + s1 <= total_2);
    assert_eq!(total_2 % align_2, 0);

    // 3-field struct packing
    let off0 = align_up(0, a0);
    let off1 = align_up(off0 + s0, a1);
    let off2 = align_up(off1 + s1, a2);
    let struct_align = a0.max(a1).max(a2);
    let total_size = align_up(off2 + s2, struct_align);

    assert_eq!(off0 % a0, 0);
    assert_eq!(off1 % a1, 0);
    assert_eq!(off2 % a2, 0);
    assert!(off0 + s0 <= off1);
    assert!(off1 + s1 <= off2);
    assert!(off2 + s2 <= total_size);
    assert_eq!(total_size % struct_align, 0);

    // Concrete `LayoutCache::struct_layout` over symbolic 3-field MIR types.
    let mut module = MirModule::new("kani_struct");
    let t0 = symbolic_scalar_mir_type(kani::any());
    let t1 = symbolic_scalar_mir_type(kani::any());
    let t2 = symbolic_scalar_mir_type(kani::any());
    let sid = module.add_struct(
        "Sym3",
        vec![
            FieldDef::immutable("f0", t0),
            FieldDef::immutable("f1", t1),
            FieldDef::immutable("f2", t2),
        ],
        true,
        false,
        false,
        Span::DUMMY,
    );
    let mut cache = LayoutCache::default();
    let sl = cache.struct_layout(&module, sid).clone();
    assert_eq!(sl.fields.len(), 3);
    assert!(sl.align.is_power_of_two());
    assert_eq!(sl.size % sl.align, 0);
    assert_eq!(sl.fields[0].offset % sl.fields[0].align, 0);
    assert_eq!(sl.fields[1].offset % sl.fields[1].align, 0);
    assert_eq!(sl.fields[2].offset % sl.fields[2].align, 0);
    assert!(sl.fields[0].offset + sl.fields[0].size <= sl.fields[1].offset);
    assert!(sl.fields[1].offset + sl.fields[1].size <= sl.fields[2].offset);
    assert!(sl.fields[2].offset + sl.fields[2].size <= sl.size);
}

/// Proves tagged-enum layout invariants: discriminant tag `[0 .. 4)` NEVER
/// overlaps variant payload `[payload_offset .. payload_offset + variant_size)`,
/// `payload_offset % max_payload_align == 0`, and `total_size` fits every variant
/// and is a multiple of `enum_align`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_tagged_enum_layout_invariants() {
    let v0_size: usize = kani::any();
    let v1_size: usize = kani::any();
    kani::assume(v0_size <= 1024);
    kani::assume(v1_size <= 1024);

    let v0_align = pow2_align(kani::any());
    let v1_align = pow2_align(kani::any());

    let tag_size = 4usize;
    let tag_align = 4usize;
    let max_payload_align = v0_align.max(v1_align);
    let payload_offset = align_up(tag_size, max_payload_align);
    let enum_align = tag_align.max(max_payload_align);

    let v0_end = payload_offset + v0_size;
    let v1_end = payload_offset + v1_size;
    let max_end = tag_size.max(v0_end).max(v1_end);
    let total_size = align_up(max_end, enum_align);

    // Discriminant tag `[0..tag_size)` NEVER overlaps variant payloads.
    assert!(payload_offset >= tag_size);
    assert_eq!(payload_offset % max_payload_align, 0);
    assert_eq!(payload_offset % v0_align, 0);
    assert_eq!(payload_offset % v1_align, 0);
    assert!(v0_end <= total_size);
    assert!(v1_end <= total_size);
    assert_eq!(total_size % enum_align, 0);

    // Concrete `LayoutCache::enum_layout` over symbolic 2-variant MIR enum.
    let mut module = MirModule::new("kani_enum");
    let e0 = symbolic_scalar_mir_type(kani::any());
    let e1 = symbolic_scalar_mir_type(kani::any());
    let eid = module.add_enum(
        "SymEnum",
        vec![
            EnumVariantDef::new(0, "a", vec![e0]),
            EnumVariantDef::new(1, "b", vec![e1]),
        ],
        true,
        false,
        false,
        Span::DUMMY,
    );
    let mut cache = LayoutCache::default();
    let el = cache.enum_layout(&module, eid).clone();
    assert!(el.has_tag);
    assert_eq!(el.tag_offset, 0);
    assert!(el.payload_offset >= 4);
    assert!(el.align >= 4 && el.align.is_power_of_two());
    assert_eq!(el.size % el.align, 0);
    for v in &el.variants {
        assert!(v.end_offset <= el.size);
        for f in &v.fields {
            assert!(f.offset >= el.payload_offset);
            assert_eq!(f.offset % f.align, 0);
            assert!(f.offset + f.size <= v.end_offset);
        }
    }
}

/// Proves `ThreeExit` `OutcomeHeader` total buffer geometry:
/// `align_up(OUTCOME_HEADER_SIZE + ret_size.max(err_size), 16)` is ALWAYS `>= 16`,
/// 16-byte aligned, and fits both `ret_size` and `err_size` at offset `16` without
/// overlapping the 16-byte `OutcomeHeader`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_three_exit_outcome_header_layout() {
    let ret_size: usize = kani::any();
    let err_size: usize = kani::any();
    kani::assume(ret_size <= 1 << 20);
    kani::assume(err_size <= 1 << 20);

    let payload_size = ret_size.max(err_size);
    let total_size = align_up(OUTCOME_HEADER_SIZE + payload_size, 16);

    assert_eq!(OUTCOME_HEADER_SIZE, 16);
    assert!(total_size >= OUTCOME_HEADER_SIZE);
    assert_eq!(total_size % 16, 0);
    assert!(OUTCOME_HEADER_SIZE + ret_size <= total_size);
    assert!(OUTCOME_HEADER_SIZE + err_size <= total_size);
    assert!(total_size - (OUTCOME_HEADER_SIZE + payload_size) < 16);

    // Concrete `compute_func_abi` check for `ThreeExit` mode.
    let mut module = MirModule::new("kani_abi");
    let ret_ty = symbolic_scalar_mir_type(kani::any());
    let err_ty = symbolic_scalar_mir_type(kani::any());
    let mut fb = MirBuilder::new_function(FuncId::new(0), "f", vec![], ret_ty, Span::DUMMY);
    fb.func_mut().is_cancellable = true;
    fb.func_mut().error_ty = Some(err_ty);
    let fid = module.add_function(fb.finish());
    let mut cache = LayoutCache::default();
    if let Some(func) = module.function(fid) {
        let abi = compute_func_abi(&module, func, &mut cache, SupportedTarget::MacOsArm64);
        assert_eq!(abi.mode, FuncAbiMode::ThreeExit);
        assert!(abi.outcome_total_size >= OUTCOME_HEADER_SIZE);
        assert_eq!(abi.outcome_total_size % 16, 0);
        assert!(OUTCOME_HEADER_SIZE + abi.ret_size <= abi.outcome_total_size);
        assert!(OUTCOME_HEADER_SIZE + abi.err_size <= abi.outcome_total_size);
    }
}

#[cfg(test)]
mod smoke {
    use super::*;

    #[test]
    fn kani_smoke_check() {
        proof_align_up_invariants_and_overflow_behavior();
        proof_struct_packing_two_and_three_fields();
        proof_tagged_enum_layout_invariants();
        proof_three_exit_outcome_header_layout();
    }
}
