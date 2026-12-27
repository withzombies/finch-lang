//! Check the emitted operations, even when the site's counts remain unchanged.
use finch_abi::symbols;
use finch_mir::{
    ClassKind, FieldDef, HandoffArg, HandoffMeta, HandoffMode, LocalId, MirBuilder, MirCallee,
    MirFunction, MirModule, MirType, Operand, Place, Rvalue, Span, StatementKind, TerminatorKind,
    VerifyErrorKind, run_module_pipeline, verify_function,
};

const S: Span = Span::DUMMY;

#[allow(clippy::expect_used, clippy::panic)]
fn cyclic_owner() -> (MirModule, MirFunction) {
    let mut module = MirModule::new("retired_owner");
    let payload = MirType::array(MirType::String);
    let holder = module.add_class(
        "Owner",
        vec![FieldDef::immutable("values", payload.clone())],
        false,
        true,
        true,
        false,
        ClassKind::User,
        S,
    );
    // A `par let` child takes the array after its scope.
    let mut child = MirBuilder::new_function(
        module.next_func_id(),
        "child",
        vec![(None, MirType::RawPtr, S), (None, payload.clone(), S)],
        MirType::Void,
        S,
    );
    child.ret(S);
    let entry = module.add_function(child.finish());
    let mut b = MirBuilder::new_function(
        module.next_func_id(),
        "send",
        vec![(None, MirType::RawPtr, S), (None, payload, S)],
        MirType::Void,
        S,
    );
    // The array is acyclic. An owner that can cycle also retains this array.
    let owner = b.new_local(MirType::Class(holder), false, None, S);
    let value = LocalId::new(2);
    b.assign(
        owner,
        Rvalue::AllocClass {
            class_id: holder,
            fields: vec![Operand::copy_local(value)],
        },
        S,
    );
    let done = b.new_block();
    let cancelled = b.new_block();
    b.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(finch_mir::MirConst::FnPtr(entry)),
            Operand::move_local(value),
        ],
        None,
        done,
        None,
        Some(cancelled),
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 2,
                mode: HandoffMode::Transfer,
                aliases: vec![owner, owner],
                relies_on_drain: false,
            }],
        }),
        S,
    );
    b.switch_to_block(cancelled);
    b.propagate_cancel(S);
    b.switch_to_block(done);
    b.ret(S);
    let id = module.add_function(b.finish());
    let stats = run_module_pipeline(&mut module).expect("valid handoff");
    let function = module.functions[id.index()].clone();
    assert_eq!(stats.handoff.aliases_retired, 1);
    assert_eq!(stats.handoff.flushes_inserted, 1);
    assert_eq!(stats.handoff.make_shared_leaves_inserted, 1);
    let [.., release, end, flush, promotion] = function.blocks[0].statements.as_slice() else {
        panic!("incomplete transfer");
    };
    assert!(
        matches!(&release.kind, StatementKind::RcDec { place, cyclic: true } if place == &Place::local(owner))
    );
    assert!(matches!(end.kind, StatementKind::StorageDead(id) if id == owner));
    assert!(matches!(flush.kind, StatementKind::FlushSuspects));
    let TerminatorKind::Call { args, .. } =
        &function.blocks[0].terminator.as_ref().expect("send").kind
    else {
        panic!("expected a publication call");
    };
    assert!(
        matches!(&promotion.kind, StatementKind::MakeSharedLeaves(place) if args[2].place() == Some(place))
    );
    (module, function)
}

#[allow(clippy::expect_used)]
fn assert_bad_promotion(m: &MirModule, f: &MirFunction) {
    let errors = verify_function(m, f).expect_err("invalid promotion");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e.kind, VerifyErrorKind::InvalidStructure(_))
                && e.message
                    .contains("argument #2 requires `MakeSharedLeaves`")),
        "{errors:?}"
    );
}

#[test]
fn an_acyclic_payload_still_requires_draining_a_retired_cyclic_owner() {
    let (m, mut f) = cyclic_owner();
    f.blocks[0]
        .statements
        .retain(|s| !matches!(s.kind, StatementKind::FlushSuspects));
    let errors = verify_function(&m, &f).expect_err("cyclic owner still needs a flush");
    assert!(
        errors.iter().any(|e| matches!(
            e.kind,
            VerifyErrorKind::MissingFlushSuspects { arg_index: 2 }
        )),
        "{errors:?}"
    );
}

#[test]
fn a_leaf_promotion_cannot_precede_the_last_flush() {
    let (m, mut f) = cyclic_owner();
    let statements = &mut f.blocks[0].statements;
    let index = statements
        .iter()
        .position(|s| matches!(s.kind, StatementKind::FlushSuspects))
        .expect("drain");
    assert!(matches!(
        statements[index + 1].kind,
        StatementKind::MakeSharedLeaves(_)
    ));
    statements.swap(index, index + 1);
    assert_bad_promotion(&m, &f);
}

#[test]
fn a_transfer_must_promote_its_shared_leaves() {
    let (m, mut f) = cyclic_owner();
    f.blocks[0]
        .statements
        .retain(|s| !matches!(s.kind, StatementKind::MakeSharedLeaves(_)));
    assert_bad_promotion(&m, &f);
}

#[test]
fn a_leaf_promotion_cannot_undo_a_root_promotion() {
    let (m, mut f) = cyclic_owner();
    let statements = &mut f.blocks[0].statements;
    let last = statements.len() - 1;
    let StatementKind::MakeSharedLeaves(place) = &statements[last].kind else {
        panic!("expected leaf publication");
    };
    let root = finch_mir::Statement::new(StatementKind::MakeShared(place.clone()), S);
    statements.insert(last, root);
    assert_bad_promotion(&m, &f);
    f.blocks[0].statements.pop();
    assert_bad_promotion(&m, &f);
}

#[test]
fn moving_a_projected_copy_into_an_outgoing_slot_keeps_its_original_mode() {
    let mut m = MirModule::new("projected");
    let array = MirType::array(MirType::String);
    let tuple = MirType::Tuple(vec![array.clone()]);
    let mut child = MirBuilder::new_function(
        m.next_func_id(),
        "child",
        vec![
            (None, MirType::RawPtr, S),
            (None, array, S),
            (None, MirType::String, S),
        ],
        MirType::Void,
        S,
    );
    child.ret(S);
    let entry = m.add_function(child.finish());
    let mut b = MirBuilder::new_function(
        m.next_func_id(),
        "send",
        vec![(None, MirType::RawPtr, S), (None, tuple, S)],
        MirType::Void,
        S,
    );
    let done = b.new_block();
    let cancel = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(finch_mir::MirConst::FnPtr(entry)),
            Operand::Copy(Place::local(LocalId::new(2)).field(0)),
            Operand::const_str("fresh second claim"),
        ],
        None,
        done,
        None,
        Some(cancel),
        false,
        S,
    );
    b.switch_to_block(cancel);
    b.propagate_cancel(S);
    b.switch_to_block(done);
    b.ret(S);
    let id = m.add_function(b.finish());
    let stats = run_module_pipeline(&mut m).expect("shared projection");
    assert_eq!(stats.handoff.make_shared_inserted, 1);
    let block = &m.functions[id.index()].blocks[0];
    let TerminatorKind::Call {
        args,
        handoff: Some(site),
        ..
    } = &block.terminator.as_ref().expect("send").kind
    else {
        panic!("missing original mode");
    };
    assert_eq!(site.args.len(), 2);
    assert_eq!(site.args[0].mode, HandoffMode::ShareCopy);
    assert_eq!(site.args[1].mode, HandoffMode::Transfer);
    assert!(matches!(&args[2], Operand::Move(place) if place.is_local()));
    assert!(
        matches!(&block.statements.last().expect("root publication").kind,
        StatementKind::MakeShared(place) if args[2].place() == Some(place))
    );
}
