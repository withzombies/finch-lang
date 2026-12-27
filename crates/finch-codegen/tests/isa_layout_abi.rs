//! Unit tests for target validation, Cranelift ISA setup, concrete machine layouts,
//! and Direct / ThreeExit calling conventions.

use finch_abi::{OBJ_HEADER_SIZE, OUTCOME_HEADER_SIZE, SupportedTarget};
use finch_codegen::{
    CodegenError, CodegenOptions, CompiledObject, EntryMode, FuncAbiMode, LayoutCache, OptLevel,
    StorageRepr, build_isa, compile_module, compute_func_abi, validate_os_arch,
    validate_target_triple,
};
use finch_diagnostics::Span;
use finch_mir::{
    ClassKind, EnumShape, EnumVariantDef, FieldDef, FuncId, LocalId, MirBuilder, MirCallee,
    MirModule, MirType, Operand, Place, Rvalue,
};
use object::{Object, ObjectSymbol};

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
        SupportedTarget::LinuxX64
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
        assert!(matches!(err, CodegenError::UnsupportedTarget(_)), "{err}");
        assert!(err.to_string().contains("unsupported Finch target"));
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

    let mut main = MirBuilder::new_function(
        m.next_func_id(),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    main.ret(Span::DUMMY);
    m.entry_fn = Some(m.add_function(main.finish()));

    #[cfg(feature = "cross-compile")]
    let targets: &[SupportedTarget] = &[
        SupportedTarget::MacOsArm64,
        SupportedTarget::LinuxArm64,
        SupportedTarget::LinuxX64,
    ];
    #[cfg(not(feature = "cross-compile"))]
    let targets: &[SupportedTarget] = match SupportedTarget::host().unwrap() {
        SupportedTarget::MacOsArm64 | SupportedTarget::LinuxArm64 => {
            &[SupportedTarget::MacOsArm64, SupportedTarget::LinuxArm64]
        }
        SupportedTarget::LinuxX64 => &[SupportedTarget::LinuxX64],
    };

    for &target in targets {
        let isa = build_isa(target, OptLevel::Speed, false).expect("ISA should construct");
        assert_eq!(
            isa.triple().architecture.to_string(),
            match target {
                SupportedTarget::MacOsArm64 | SupportedTarget::LinuxArm64 => "aarch64",
                SupportedTarget::LinuxX64 => "x86_64",
            }
        );

        // A saved executable object must carry the ABI guard even when
        // linked separately from the compiler's archive checks.
        let program = compile_module(&m, &CodegenOptions::for_target(target)).unwrap();
        let object = object::File::parse(program.object_bytes.as_slice()).unwrap();
        let prefix = if target == SupportedTarget::MacOsArm64 {
            "_"
        } else {
            ""
        };
        let entry = format!("{prefix}rt_runtime_main_abi_{}", finch_abi::ABI_VERSION);
        assert!(
            object
                .symbol_by_name(&entry)
                .is_some_and(|s| s.is_undefined()),
            "{target:?} lacks {entry}"
        );

        let opts = CodegenOptions::for_target(target).with_entry_mode(EntryMode::Library);
        let obj = compile_module(&m, &opts).expect("object emission should succeed");
        assert!(!obj.object_bytes.is_empty());

        // Verify Mach-O magic (`0xFEEDFACF` LE -> CF FA ED FE) vs ELF magic (`\x7FELF`).
        match target {
            SupportedTarget::MacOsArm64 => {
                assert_eq!(&obj.object_bytes[..4], &[0xCF, 0xFA, 0xED, 0xFE]);
            }
            SupportedTarget::LinuxArm64 | SupportedTarget::LinuxX64 => {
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
    m.set_enum_shape(opt_id, EnumShape::Optional);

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
    assert_eq!(cl.payload_offset + cl.fields[0].offset, OBJ_HEADER_SIZE);
    assert_eq!(cl.payload_offset + cl.fields[1].offset, OBJ_HEADER_SIZE + 8);
    assert!(cl.fields[1].is_weak);
    assert_eq!(cl.fields[1].size, 8);

    let closure_l = cache.type_layout(
        &m,
        &MirType::Closure {
            abi: finch_mir::ClosureAbi::Outcome(None),
            params: vec![MirType::i64()],
            ret: Box::new(MirType::i64()),
            is_send: false,
        },
    );
    assert_eq!(closure_l.size, 16);
    assert_eq!(closure_l.align, 8);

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

#[test]
fn builtin_codegen_rejects_stale_forged_and_incompatible_calls() {
    use finch_abi::builtins::BuiltinId;

    let emit = |callee, arg: MirType, result| {
        let mut module = MirModule::new("typed_builtins");
        let mut b = MirBuilder::new_function(
            FuncId::new(0),
            "call",
            vec![(Some("x".into()), arg, Span::DUMMY)],
            result,
            Span::DUMMY,
        );
        b.func_mut().is_cancellable = false;
        let after = b.new_block();
        b.call(
            callee,
            vec![Operand::copy_local(LocalId::new(1))],
            Some(Place::local(LocalId::RETURN_PLACE)),
            after,
            None,
            None,
            false,
            Span::DUMMY,
        );
        b.switch_to_block(after);
        b.ret(Span::DUMMY);
        module.add_function(b.finish());
        let opts = CodegenOptions::for_target(SupportedTarget::host().unwrap())
            .with_entry_mode(EntryMode::Library);
        compile_module(&module, &opts)
    };
    let sqrt = MirCallee::Builtin(BuiltinId::rt_math_sqrt);
    emit(sqrt.clone(), MirType::Float64, MirType::Float64).unwrap();
    assert!(emit(sqrt.clone(), MirType::i64(), MirType::Float64).is_err());
    assert!(emit(sqrt, MirType::Float64, MirType::i64()).is_err());
    for callee in [
        MirCallee::foreign("rt_math_sqrt"),
        MirCallee::runtime("rt_math_sqrt"),
        MirCallee::runtime("rt_batt_math_unary"),
        MirCallee::runtime("unknown_runtime_operation"),
        MirCallee::Builtin(BuiltinId::rt_math_pow),
    ] {
        assert!(emit(callee, MirType::Float64, MirType::Float64).is_err());
    }
}

/// A builtin and a Rust wrapper take an `Optional` that lowering recorded.
/// An enum of the program with the same cases, names and tags is refused.
#[test]
fn only_a_recorded_optional_crosses_to_a_builtin_or_to_rust() {
    use finch_abi::builtins::BuiltinId;
    use finch_mir::ir::{RustFunctionAbi, RustSlot};

    let emit = |shape, rust: bool| {
        let mut module = MirModule::new("shapes");
        let maybe = module.add_enum(
            "Maybe",
            vec![
                EnumVariantDef::new(0, "none", vec![]),
                EnumVariantDef::new(1, "some", vec![MirType::Float64]),
            ],
            true,
            false,
            false,
            Span::DUMMY,
        );
        module.set_enum_shape(maybe, shape);
        let callee = if rust {
            // The text as a pointer and a length, then where to write `.some`.
            let abi = RustFunctionAbi {
                params: vec![RustSlot::Pointer, RustSlot::U64, RustSlot::Pointer],
                result: Some(RustSlot::I8),
                ..RustFunctionAbi::default()
            };
            module.rust_functions.insert("parse".into(), abi);
            MirCallee::foreign("parse")
        } else {
            MirCallee::Builtin(BuiltinId::rt_text_parse_float64)
        };
        let mut b = MirBuilder::new_function(
            FuncId::new(0),
            "call",
            vec![(Some("text".into()), MirType::String, Span::DUMMY)],
            MirType::Enum(maybe),
            Span::DUMMY,
        );
        b.func_mut().is_cancellable = false;
        let after = b.new_block();
        b.call(
            callee,
            vec![Operand::copy_local(LocalId::new(1))],
            Some(Place::local(LocalId::RETURN_PLACE)),
            after,
            None,
            None,
            false,
            Span::DUMMY,
        );
        b.switch_to_block(after);
        b.rc_dec(LocalId::new(1), false, Span::DUMMY);
        b.ret(Span::DUMMY);
        module.add_function(b.finish());
        let opts = CodegenOptions::for_target(SupportedTarget::host().unwrap())
            .with_entry_mode(EntryMode::Library);
        compile_module(&module, &opts).map(|_| ())
    };
    for rust in [false, true] {
        emit(EnumShape::Optional, rust).unwrap();
        let reason = if rust {
            "unsupported Rust wrapper layout"
        } else {
            "private call does not match the declaration of rt_text_parse_float64"
        };
        for shape in [EnumShape::Other, EnumShape::Result] {
            let refused = emit(shape, rust).unwrap_err();
            assert!(format!("{refused:?}").contains(reason), "{refused:?}");
        }
    }
}

/// The check for unknown keys returns only a status. Which tag stands for an
/// unknown key depends on the error enum, so codegen writes one only for an
/// enum that lowering recorded as `JsonError` or `DecodeError`. An enum with
/// the same case names is refused, where a guessed tag was once written.
#[test]
fn a_checked_call_writes_an_error_case_only_by_the_identity_of_the_enum() {
    use finch_abi::prelude_cases::PreludeEnum;
    use finch_abi::symbols::RT_CODEC_DEC_CHECK_UNKNOWN;

    let span = Span::from_offsets(finch_diagnostics::FileId::new(1), 20, 31);
    let emit = |shape| {
        let mut module = MirModule::new("checked");
        let cases = PreludeEnum::JsonError.case_names().iter().zip(0..);
        let cases = cases.map(|(name, tag)| EnumVariantDef::new(tag, *name, vec![MirType::String]));
        let error = module.add_enum("Problem", cases.collect(), true, false, false, span);
        module.set_enum_shape(error, shape);
        let result = module.add_enum(
            "Result<Void, Problem>",
            vec![
                EnumVariantDef::new(0, "ok", vec![MirType::Void]),
                EnumVariantDef::new(1, "err", vec![MirType::Enum(error)]),
            ],
            true,
            false,
            false,
            span,
        );
        module.set_enum_shape(result, EnumShape::Result);
        let mut b = MirBuilder::new_function(
            FuncId::new(0),
            "check",
            vec![(Some("decoder".into()), MirType::RawPtr, span)],
            MirType::Enum(result),
            span,
        );
        b.func_mut().is_cancellable = false;
        let after = b.new_block();
        b.call(
            MirCallee::runtime(RT_CODEC_DEC_CHECK_UNKNOWN),
            vec![Operand::copy_local(LocalId::new(1))],
            Some(Place::local(LocalId::RETURN_PLACE)),
            after,
            None,
            None,
            false,
            span,
        );
        b.switch_to_block(after);
        b.ret(span);
        module.add_function(b.finish());
        let opts = CodegenOptions::for_target(SupportedTarget::host().unwrap())
            .with_entry_mode(EntryMode::Library);
        compile_module(&module, &opts).map(|_| ())
    };
    emit(EnumShape::Prelude(PreludeEnum::JsonError)).unwrap();
    emit(EnumShape::Prelude(PreludeEnum::DecodeError)).unwrap();
    for shape in [EnumShape::Other, EnumShape::Prelude(PreludeEnum::IOError)] {
        let CodegenError::InvalidMir {
            function,
            message,
            span,
        } = emit(shape).unwrap_err()
        else {
            panic!("expected invalid MIR for {shape:?}");
        };
        assert_eq!(function, "check");
        assert_eq!(span.range(), 20..31);
        assert!(
            message.contains("expected a JsonError or a DecodeError"),
            "{message}"
        );
    }
}

fn emit_imports(
    calls: impl IntoIterator<Item = (MirCallee, Vec<Operand>)>,
) -> Result<CompiledObject, CodegenError> {
    let mut module = MirModule::new("imports");
    let span = Span::from_offsets(finch_diagnostics::FileId::new(1), 12, 18);
    let mut b = MirBuilder::new_function(FuncId::new(0), "caller", vec![], MirType::i64(), span);
    for (callee, args) in calls {
        let next = b.new_block();
        b.call(
            callee,
            args,
            Some(Place::local(LocalId::RETURN_PLACE)),
            next,
            None,
            None,
            false,
            span,
        );
        b.switch_to_block(next);
    }
    b.ret(span);
    module.add_function(b.finish());
    let options = CodegenOptions::host()?
        .with_entry_mode(EntryMode::Library)
        .with_capture_clif(true);
    compile_module(&module, &options)
}

#[test]
fn fixed_signatures_reject_missing_and_extra_abi_arguments_at_the_call() {
    use finch_abi::symbols::RT_TEST_CASE_INDEX;
    for callee in [
        MirCallee::runtime(RT_TEST_CASE_INDEX),
        MirCallee::foreign(RT_TEST_CASE_INDEX),
    ] {
        let valid = (callee.clone(), vec![Operand::const_i64(4)]);
        for args in [vec![], vec![Operand::const_i64(4), Operand::const_i64(5)]] {
            let count = args.len();
            let error = emit_imports([valid.clone(), (callee.clone(), args)])
                .expect_err("every call must match the imported signature");
            let CodegenError::InvalidMir {
                function,
                message,
                span,
            } = error
            else {
                panic!("unexpected error: {error}");
            };
            assert_eq!(function, "caller");
            assert_eq!(span.range(), 12..18);
            assert!(message.contains(RT_TEST_CASE_INDEX), "{message}");
            assert!(message.contains(&format!("found {count}")), "{message}");
        }
    }
}

#[test]
fn repeated_imports_keep_the_first_declaration_order() {
    use finch_abi::symbols::RT_TEST_CASE_INDEX;
    let runtime = (
        MirCallee::runtime(RT_TEST_CASE_INDEX),
        vec![Operand::const_i64(1)],
    );
    let foreign = (MirCallee::foreign("read_port"), vec![]);
    let ir = emit_imports([runtime.clone(), foreign.clone(), runtime, foreign])
        .unwrap()
        .clif_ir
        .unwrap();
    let imports: Vec<_> = ir
        .lines()
        .filter_map(|line| {
            let (decl, name) = line.split_once(" ; ")?;
            [RT_TEST_CASE_INDEX, "read_port"].contains(&name).then(|| {
                let number = decl
                    .split_once("u0:")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .next()
                    .unwrap();
                (name, number.parse::<u32>().unwrap())
            })
        })
        .collect();
    assert_eq!(imports.len(), 2, "{ir}");
    assert_eq!(imports[0].0, RT_TEST_CASE_INDEX);
    assert_eq!(imports[1].0, "read_port");
    assert!(imports[0].1 < imports[1].1);
}

#[test]
fn foreign_signatures_must_agree_at_every_call() {
    let symbol = MirCallee::foreign("read_port");
    let call = (symbol.clone(), vec![Operand::const_i64(1)]);
    emit_imports([call.clone(), call.clone()]).expect("consistent foreign imports");
    // A second call used to inherit the first signature, causing the generic
    // ABI adapter to pad this missing argument with a zero.
    let error = emit_imports([call, (symbol, vec![])]).expect_err("missing foreign argument");
    assert!(
        matches!(error, CodegenError::Module(msg) if msg.contains("read_port") && msg.contains("incompatible"))
    );
}

#[test]
fn cached_imports_do_not_grant_runtime_or_builtin_authority() {
    use finch_abi::builtins::BuiltinId;
    let name = "read_port";
    let error = emit_imports([
        (MirCallee::foreign(name), vec![]),
        (MirCallee::runtime(name), vec![]),
    ])
    .expect_err("foreign name cannot become a runtime call");
    assert!(
        error
            .to_string()
            .contains("unknown runtime operation read_port")
    );

    let key = BuiltinId::rt_task_key;
    let symbol = key.declaration().symbol;
    for forged in [MirCallee::runtime(symbol), MirCallee::foreign(symbol)] {
        let error = emit_imports([(MirCallee::Builtin(key), vec![]), (forged, vec![])])
            .expect_err("a builtin declaration does not authorize calls by name");
        assert!(error.to_string().contains("requires a trusted declaration"));
    }
}
