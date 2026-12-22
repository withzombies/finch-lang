use finch_abi::TypeFlags;
use finch_diagnostics::Span;
use finch_mir::{
    BinaryOp, ClassKind, EnumVariantDef, FieldDef, FuncId, LocalId, MirFunction, MirModule,
    MirType, Place, TraitId,
};

#[test]
fn mir_type_ownership_queries_cover_all_variants() {
    let mut m = MirModule::new("types_test");

    // Plain value struct (no ARC, Send, acyclic)
    let point_id = m.add_struct(
        "Point",
        vec![
            FieldDef::immutable("x", MirType::i64()),
            FieldDef::immutable("y", MirType::i64()),
        ],
        true,
        false,
        false,
        Span::DUMMY,
    );

    // ARC-containing value struct (String field -> needs_arc=true, Send, acyclic)
    let user_id = m.add_struct(
        "User",
        vec![
            FieldDef::immutable("id", MirType::i64()),
            FieldDef::immutable("name", MirType::String),
        ],
        true,
        false,
        false,
        Span::DUMMY,
    );

    // Acyclic class with Drop (needs_arc=true, !is_send, !can_cycle, !reaches_cycle)
    let token_id = m.add_class(
        "Token",
        vec![FieldDef::immutable("id", MirType::i64())],
        true,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    // Cyclic class Node (can_cycle=true, reaches_cycle=true, !is_send)
    let node_id = m.add_class(
        "Node",
        vec![FieldDef::immutable("name", MirType::String)],
        false,
        true,
        true,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    // Struct wrapping a cyclic Node -> needs_arc=true, reaches_cycle=true, !is_send
    let holder_id = m.add_struct(
        "Holder",
        vec![FieldDef::immutable("node", MirType::Class(node_id))],
        false,
        false,
        true,
        Span::DUMMY,
    );

    // Enum Never (0 variants -> !needs_arc, Send)
    let never_id = m.add_enum("Never", vec![], true, false, false, Span::DUMMY);

    // Enum Result<String, Int> -> needs_arc=true, Send
    let result_str_id = m.add_enum(
        "Result<String, Int>",
        vec![
            EnumVariantDef::new(0, "ok", vec![MirType::String]),
            EnumVariantDef::new(1, "err", vec![MirType::i64()]),
        ],
        true,
        false,
        false,
        Span::DUMMY,
    );

    // Opaque Send ARC handle (e.g. Socket)
    let socket_id = m.add_opaque("Socket", true, true, false, false, true);

    // Scalars
    for ty in [
        MirType::Void,
        MirType::Bool,
        MirType::i64(),
        MirType::u64(),
        MirType::i8(),
        MirType::u8(),
        MirType::i16(),
        MirType::u16(),
        MirType::i32(),
        MirType::u32(),
        MirType::Float64,
        MirType::FnPtr {
            params: vec![MirType::i64()],
            ret: Box::new(MirType::i64()),
        },
    ] {
        assert!(!ty.needs_arc(&m), "{ty:?} should not need ARC");
        assert!(ty.is_send(&m), "{ty:?} should be Send");
        assert!(!ty.can_cycle(&m));
        assert!(!ty.reaches_cycle(&m));
    }

    // RawPtr
    assert!(!MirType::RawPtr.needs_arc(&m));
    assert!(!MirType::RawPtr.is_send(&m));

    // String & collections
    assert!(MirType::String.needs_arc(&m));
    assert!(MirType::String.is_send(&m));
    assert!(!MirType::String.reaches_cycle(&m));
    assert!(!MirType::String.has_shareable_leaves(&m));

    let arr_int = MirType::array(MirType::i64());
    assert!(arr_int.needs_arc(&m));
    assert!(arr_int.is_send(&m));
    assert!(!arr_int.reaches_cycle(&m));
    assert!(!arr_int.has_shareable_leaves(&m));

    let arr_str = MirType::array(MirType::String);
    assert!(arr_str.needs_arc(&m));
    assert!(arr_str.is_send(&m));
    assert!(!arr_str.reaches_cycle(&m));
    assert!(arr_str.has_shareable_leaves(&m));

    let arr_node = MirType::array(MirType::Class(node_id));
    assert!(arr_node.needs_arc(&m));
    assert!(!arr_node.is_send(&m));
    assert!(arr_node.reaches_cycle(&m));

    let dict_str_int = MirType::dict(MirType::String, MirType::i64());
    assert!(dict_str_int.needs_arc(&m));
    assert!(dict_str_int.is_send(&m));
    assert!(!dict_str_int.reaches_cycle(&m));

    let set_node = MirType::set(MirType::Class(node_id));
    assert!(set_node.needs_arc(&m));
    assert!(!set_node.is_send(&m));
    assert!(set_node.reaches_cycle(&m));

    // Tuples
    let tup_scalar = MirType::Tuple(vec![MirType::i64(), MirType::Bool]);
    assert!(!tup_scalar.needs_arc(&m));
    assert!(tup_scalar.is_send(&m));

    let tup_arc = MirType::Tuple(vec![MirType::i64(), MirType::String]);
    assert!(tup_arc.needs_arc(&m));
    assert!(tup_arc.is_send(&m));
    assert!(tup_arc.has_shareable_leaves(&m));

    // Nominal structs, enums, classes
    assert!(!MirType::Struct(point_id).needs_arc(&m));
    assert!(MirType::Struct(point_id).is_send(&m));

    assert!(MirType::Struct(user_id).needs_arc(&m));
    assert!(MirType::Struct(user_id).is_send(&m));
    assert!(!MirType::Struct(user_id).reaches_cycle(&m));
    assert!(MirType::Struct(user_id).has_shareable_leaves(&m));

    assert!(MirType::Struct(holder_id).needs_arc(&m));
    assert!(!MirType::Struct(holder_id).is_send(&m));
    assert!(MirType::Struct(holder_id).reaches_cycle(&m));

    assert!(!MirType::Enum(never_id).needs_arc(&m));
    assert!(MirType::Enum(never_id).is_send(&m));

    assert!(MirType::Enum(result_str_id).needs_arc(&m));
    assert!(MirType::Enum(result_str_id).is_send(&m));

    assert!(MirType::Class(token_id).needs_arc(&m));
    assert!(!MirType::Class(token_id).is_send(&m));
    assert!(!MirType::Class(token_id).can_cycle(&m));
    assert!(!MirType::Class(token_id).reaches_cycle(&m));
    assert!(m.class_def(token_id).unwrap().type_flags().has_drop());
    assert!(m.class_def(token_id).unwrap().type_flags().is_class());

    assert!(MirType::Class(node_id).needs_arc(&m));
    assert!(MirType::Class(node_id).can_cycle(&m));
    assert!(MirType::Class(node_id).reaches_cycle(&m));
    assert!(MirType::Class(node_id).has_shareable_leaves(&m));
    assert!(m.class_def(node_id).unwrap().type_flags().can_cycle());

    // Closure & Existential
    let closure_ty = MirType::Closure {
        abi: finch_mir::ClosureAbi::Outcome(None),
        params: vec![MirType::i64()],
        ret: Box::new(MirType::Void),
        is_send: false,
    };
    assert!(closure_ty.needs_arc(&m));
    assert!(!closure_ty.is_send(&m));
    assert!(closure_ty.reaches_cycle(&m));

    let ex_send = MirType::Existential {
        traits: vec![TraitId::new(1)],
        is_send: true,
    };
    assert!(ex_send.needs_arc(&m));
    assert!(ex_send.is_send(&m));
    assert!(ex_send.reaches_cycle(&m));

    let ex_local = MirType::Existential {
        traits: vec![TraitId::new(1)],
        is_send: false,
    };
    assert!(!ex_local.is_send(&m));

    // OpaqueHandle
    let sock_ty = MirType::OpaqueHandle(socket_id);
    assert!(sock_ty.needs_arc(&m));
    assert!(sock_ty.is_send(&m));
    assert!(!sock_ty.reaches_cycle(&m));

    // Witness table registration
    let wt_id = m.add_witness_table(
        "witness$Point$Display",
        TraitId::new(0),
        MirType::Struct(point_id),
        vec![FuncId::new(0)],
        TypeFlags::SHAREABLE,
    );
    assert_eq!(m.witness_table(wt_id).unwrap().methods.len(), 1);
}

#[test]
fn place_projection_types_and_weak_detection() {
    let mut m = MirModule::new("proj_test");
    let screen_id = m.add_class(
        "Screen",
        vec![FieldDef::mutable("observed", MirType::i64())],
        false,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );
    let opt_screen_id = m.add_enum(
        "Optional<Screen>",
        vec![
            EnumVariantDef::new(0, "none", vec![]),
            EnumVariantDef::new(1, "some", vec![MirType::Class(screen_id)]),
        ],
        false,
        false,
        false,
        Span::DUMMY,
    );
    let token_id = m.add_class(
        "Token",
        vec![FieldDef::weak("screen", MirType::Enum(opt_screen_id))],
        true,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    let func = MirFunction::new(
        FuncId::new(0),
        "inspect",
        vec![(Some("tok".into()), MirType::Class(token_id), Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );

    let weak_place = Place::local(LocalId::new(1)).class_field(0);
    assert_eq!(
        m.place_ty(&func, &weak_place),
        Some(MirType::Enum(opt_screen_id))
    );
    assert!(m.place_is_weak(&func, &weak_place));

    let payload_place = weak_place.variant_payload(1, 0);
    assert_eq!(
        m.place_ty(&func, &payload_place),
        Some(MirType::Class(screen_id))
    );
    assert!(!m.place_is_weak(&func, &payload_place));

    let obs_place = payload_place.class_field(0);
    assert_eq!(m.place_ty(&func, &obs_place), Some(MirType::i64()));
}

#[test]
fn binary_op_distinguishes_checked_and_wrapping_arithmetic() {
    for op in [
        BinaryOp::Add,
        BinaryOp::Sub,
        BinaryOp::Mul,
        BinaryOp::Div,
        BinaryOp::Rem,
    ] {
        assert!(op.is_checked());
        assert!(!op.is_wrapping());
    }
    for op in [BinaryOp::WrapAdd, BinaryOp::WrapSub, BinaryOp::WrapMul] {
        assert!(op.is_wrapping());
        assert!(!op.is_checked());
    }
    for op in [
        BinaryOp::Eq,
        BinaryOp::Ne,
        BinaryOp::Lt,
        BinaryOp::Le,
        BinaryOp::Gt,
        BinaryOp::Ge,
    ] {
        assert!(op.is_comparison());
        assert!(!op.is_checked());
    }
}
