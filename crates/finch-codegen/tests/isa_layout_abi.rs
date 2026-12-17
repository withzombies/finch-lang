//! Unit tests for target validation, Cranelift ISA setup, concrete machine layouts,
//! and Direct / ThreeExit calling conventions.

use finch_abi::{OBJ_HEADER_SIZE, OUTCOME_HEADER_SIZE, SupportedTarget};
use finch_codegen::{
    CodegenOptions, EntryMode, FuncAbiMode, LayoutCache, OptLevel, StorageRepr, build_isa,
    compile_module, compute_func_abi, validate_os_arch, validate_target_triple,
};
use finch_diagnostics::Span;
use finch_mir::{
    ClassKind, EnumVariantDef, FieldDef, FuncId, LocalId, MirBuilder, MirModule, MirType, Operand,
    Rvalue,
};

#[test]
fn target_validation_accepts_three_supported_and_rejects_others_before_isa() {
    assert_eq!(
        validate_target_triple("aarch64-apple-darwin").unwrap(),
        SupportedTarget::MacOsArm64
    );
    assert_eq!(
        validate_target_triple("aarch64-unknown-linux-gnu").unwrap(),
        SupportedTarget::LinuxArm64
    );
    assert_eq!(
        validate_target_triple("x86_64-unknown-linux-gnu").unwrap(),
        SupportedTarget::LinuxX86_64
    );
    assert_eq!(
        validate_os_arch("macOS", "arm64").unwrap(),
        SupportedTarget::MacOsArm64
    );

    for bad in [
        "x86_64-apple-darwin",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "wasm32-unknown-unknown",
        "riscv64gc-unknown-linux-gnu",
        "i686-unknown-linux-gnu",
        "",
    ] {
        let err = validate_target_triple(bad).expect_err("unsupported target must fail");
        let diag = err.to_diagnostic();
        assert!(diag.message.contains("unsupported Finch target"));
    }

    assert!(validate_os_arch("macOS", "x86_64").is_err());
    assert!(validate_os_arch("windows", "arm64").is_err());
}

#[test]
fn builds_cranelift_isa_and_emits_objects_for_all_three_targets() {
    let mut m = MirModule::new("cross_target_smoke");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "id_i64",
        vec![(Some("x".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(LocalId::new(1))),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);
    m.add_function(b.finish());

    // Test ISA + object emission for all supported targets enabled on this host architecture
    // (on arm64 hosts: both Mach-O macOS arm64 and ELF Linux arm64; on x86_64 hosts: Linux x86-64).
    let host = SupportedTarget::host().unwrap();
    let targets: &[SupportedTarget] = match host {
        SupportedTarget::MacOsArm64 | SupportedTarget::LinuxArm64 => {
            &[SupportedTarget::MacOsArm64, SupportedTarget::LinuxArm64]
        }
        SupportedTarget::LinuxX86_64 => &[SupportedTarget::LinuxX86_64],
    };

    for &target in targets {
        let isa = build_isa(target, OptLevel::Speed).expect("ISA should construct");
        assert_eq!(
            isa.triple().architecture.to_string(),
            match target {
                SupportedTarget::MacOsArm64 | SupportedTarget::LinuxArm64 => "aarch64",
                SupportedTarget::LinuxX86_64 => "x86_64",
            }
        );

        let opts = CodegenOptions::for_target(target).with_entry_mode(EntryMode::Library);
        let obj = compile_module(&m, &opts).expect("object emission should succeed");
        assert!(!obj.object_bytes.is_empty());

        // Verify Mach-O magic (`0xFEEDFACF` LE -> CF FA ED FE) vs ELF magic (`\x7FELF`).
        match target {
            SupportedTarget::MacOsArm64 => {
                assert_eq!(&obj.object_bytes[..4], &[0xCF, 0xFA, 0xED, 0xFE]);
            }
            SupportedTarget::LinuxArm64 | SupportedTarget::LinuxX86_64 => {
                assert_eq!(&obj.object_bytes[..4], b"\x7FELF");
            }
        }
    }
}

#[test]
fn concrete_machine_layouts_for_structs_enums_classes_closures_and_existentials() {
    let mut m = MirModule::new("layouts");

    // Struct { a: Bool (1), b: Int (8), c: UInt8 (1) } -> offsets [0, 8, 16], size 24, align 8.
    let sid = m.add_struct(
        "Mixed",
        vec![
            FieldDef::immutable("a", MirType::Bool),
            FieldDef::immutable("b", MirType::i64()),
            FieldDef::immutable("c", MirType::u8()),
        ],
        true,
        false,
        false,
        Span::DUMMY,
    );

    // Enum Optional<Int> { none, some(Int) } -> tag @ 0 (u32), payload @ 8 (i64), size 16, align 8.
    let opt_id = m.add_enum(
        "Optional<Int>",
        vec![
            EnumVariantDef::new(0, "none", vec![]),
            EnumVariantDef::new(1, "some", vec![MirType::i64()]),
        ],
        true,
        false,
        false,
        Span::DUMMY,
    );

    // Empty enum `Never` -> size 0, align 1, has_tag = false.
    let never_id = m.add_enum("Never", vec![], true, false, false, Span::DUMMY);

    // Class Node { id: Int, weak parent: Optional<Node> } -> ObjHeader(16) + id@0(8) + weak@8(8) -> alloc_size 32.
    let cid = m.add_class(
        "Node",
        vec![
            FieldDef::immutable("id", MirType::i64()),
            FieldDef::weak("parent", MirType::Enum(opt_id)),
        ],
        false,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    let mut cache = LayoutCache::build(&m);

    let sl = cache.struct_layout(&m, sid).clone();
    assert_eq!(sl.size, 24);
    assert_eq!(sl.align, 8);
    assert_eq!(sl.fields[0].offset, 0);
    assert_eq!(sl.fields[1].offset, 8);
    assert_eq!(sl.fields[2].offset, 16);

    let el = cache.enum_layout(&m, opt_id).clone();
    assert!(el.has_tag);
    assert_eq!(el.tag_offset, 0);
    assert_eq!(el.payload_offset, 8);
    assert_eq!(el.size, 16);
    assert_eq!(el.align, 8);
    assert_eq!(el.variant_by_tag(1).unwrap().fields[0].offset, 8);

    let never_l = cache.enum_layout(&m, never_id).clone();
    assert!(!never_l.has_tag);
    assert_eq!(never_l.size, 0);
    assert_eq!(never_l.align, 1);

    let cl = cache.class_layout(&m, cid).clone();
    assert_eq!(cl.payload_offset, OBJ_HEADER_SIZE);
    assert_eq!(cl.payload_size, 16);
    assert_eq!(cl.alloc_size, OBJ_HEADER_SIZE + 16);
    assert_eq!(cl.alloc_align, 8);
    assert_eq!(cl.field_offset_from_obj(0), Some(OBJ_HEADER_SIZE));
    assert_eq!(cl.field_offset_from_obj(1), Some(OBJ_HEADER_SIZE + 8));
    assert!(cl.fields[1].is_weak);
    assert_eq!(cl.fields[1].size, 8);

    let closure_l = cache.type_layout(
        &m,
        &MirType::Closure {
            params: vec![MirType::i64()],
            ret: Box::new(MirType::i64()),
        },
    );
    assert_eq!(closure_l.size, 16);
    assert_eq!(closure_l.align, 8);
    assert_eq!(closure_l.scalar_lanes.len(), 2);

    let exist_l = cache.type_layout(
        &m,
        &MirType::Existential {
            traits: vec![],
            is_send: true,
        },
    );
    assert_eq!(exist_l.size, 16);
    assert_eq!(exist_l.align, 8);

    let void_l = cache.type_layout(&m, &MirType::Void);
    assert_eq!(void_l.repr, StorageRepr::ZeroSized);
}

#[test]
fn calling_convention_selects_direct_vs_three_exit_cleanly() {
    let mut m = MirModule::new("abi_test");

    // 1. Direct leaf: `add(i64, i64) -> i64`
    let mut b1 = MirBuilder::new_function(
        FuncId::new(0),
        "add",
        vec![
            (Some("a".into()), MirType::i64(), Span::DUMMY),
            (Some("b".into()), MirType::i64(), Span::DUMMY),
        ],
        MirType::i64(),
        Span::DUMMY,
    );
    b1.func_mut().is_cancellable = false;
    let f1 = m.add_function(b1.finish());

    // 2. ThreeExit fallible/cancellable: `fetch(i64) -> Result<Int, Int>`
    let mut b2 = MirBuilder::new_function(
        FuncId::new(1),
        "fetch",
        vec![(Some("id".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b2.func_mut().is_cancellable = true;
    b2.func_mut().error_ty = Some(MirType::i64());
    let f2 = m.add_function(b2.finish());

    let mut cache = LayoutCache::build(&m);
    let abi1 = compute_func_abi(
        &m,
        m.function(f1).unwrap(),
        &mut cache,
        SupportedTarget::MacOsArm64,
    );
    assert_eq!(abi1.mode, FuncAbiMode::Direct);
    assert!(!abi1.has_sret);
    assert_eq!(abi1.signature.params.len(), 2);
    assert_eq!(abi1.signature.returns.len(), 1);

    let abi2 = compute_func_abi(
        &m,
        m.function(f2).unwrap(),
        &mut cache,
        SupportedTarget::MacOsArm64,
    );
    assert_eq!(abi2.mode, FuncAbiMode::ThreeExit);
    assert_eq!(abi2.signature.params.len(), 2); // outcome_ptr + id
    assert_eq!(abi2.signature.returns.len(), 1); // CallStatus u8
    assert_eq!(abi2.outcome_payload_size, 8);
    assert!(abi2.outcome_total_size >= OUTCOME_HEADER_SIZE + 8);
}
