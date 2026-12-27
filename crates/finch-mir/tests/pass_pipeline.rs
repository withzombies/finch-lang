//! Pass order must be identical for direct MIR builders and lowered Finch.
use finch_abi::symbols;
use finch_mir::{
    BlockId, ClassKind, FieldDef, FuncId, HandoffArg, HandoffMeta, HandoffMode, LocalId,
    MirBuilder, MirCallee, MirConst, MirFunction, MirModule, MirType, Operand, Place, Rvalue, Span,
    StatementKind, TerminatorKind, run_module_pipeline,
};

const S: Span = Span::DUMMY;

/// The entry of a `par let` child that takes one string after its scope.
/// It is the first function of the module.
const CHILD: FuncId = FuncId::new(0);
/// The function under test follows the child.
const SENDER: usize = 1;

fn add_child(m: &mut MirModule) {
    let mut child = MirBuilder::new_function(
        m.next_func_id(),
        "child",
        vec![(None, MirType::RawPtr, S), (None, MirType::String, S)],
        MirType::Void,
        S,
    );
    child.ret(S);
    assert_eq!(m.add_function(child.finish()), CHILD);
}

fn sender() -> (MirModule, MirBuilder, LocalId) {
    let mut m = MirModule::new("handoff_alias");
    add_child(&mut m);
    let mut b = MirBuilder::new_function(
        m.next_func_id(),
        "send",
        vec![(None, MirType::RawPtr, S), (None, MirType::Bool, S)],
        MirType::Void,
        S,
    );
    let alias = b.new_local(MirType::String, true, None, S);
    (m, b, alias)
}

/// Move a copy of `alias` into a child task. The caller continues in `ok`.
fn send_and_retire(b: &mut MirBuilder, alias: LocalId, ok: BlockId) {
    let payload = b.new_temp(MirType::String, None, S);
    b.assign(payload, Rvalue::Use(Operand::copy_local(alias)), S);
    let cancelled = b.new_block();
    b.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(CHILD)),
            Operand::move_local(payload),
        ],
        None,
        ok,
        None,
        Some(cancelled),
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 2,
                mode: HandoffMode::Transfer,
                aliases: vec![alias],
                relies_on_drain: true,
            }],
        }),
        S,
    );
    b.switch_to_block(cancelled);
    b.propagate_cancel(S);
}

fn drop_blocks(f: &MirFunction, alias: LocalId) -> Vec<BlockId> {
    let mut drops = Vec::new();
    for block in &f.blocks {
        for stmt in &block.statements {
            if let StatementKind::RcDec { place, .. } = &stmt.kind
                && place.is_local()
                && place.local == alias
            {
                drops.push(block.id);
            }
        }
    }
    drops
}

#[test]
fn reinitializing_a_retired_alias_restores_cleanup_in_a_later_block() {
    let (mut m, mut b, alias) = sender();
    let refill = b.new_block();
    let done = b.new_block();
    b.assign(alias, Rvalue::Use(Operand::const_str("first")), S);
    send_and_retire(&mut b, alias, refill);
    b.switch_to_block(refill);
    b.assign(alias, Rvalue::Use(Operand::const_str("second")), S);
    b.goto(done, S);
    b.switch_to_block(done);
    b.ret(S);

    m.add_function(b.finish());
    run_module_pipeline(&mut m).expect("the replacement owns a new claim");
    assert_eq!(
        drop_blocks(&m.functions[SENDER], alias),
        [BlockId::ENTRY, done]
    );
}

#[test]
fn returning_into_a_retired_alias_initializes_only_the_success_edge() {
    let (mut m, mut b, alias) = sender();
    let ok = b.new_block();
    let err = b.new_block();
    let cancel = b.new_block();
    b.assign(alias, Rvalue::Use(Operand::const_str("request")), S);
    let request = b.new_temp(MirType::String, None, S);
    b.assign(request, Rvalue::Use(Operand::copy_local(alias)), S);
    let mut meta = HandoffMeta::transfer(0);
    meta.args[0].aliases.push(alias);
    b.publish(
        MirCallee::Direct(FuncId::new(2)),
        vec![Operand::move_local(request)],
        Some(Place::local(alias)),
        ok,
        Some(err),
        Some(cancel),
        Some(meta),
        S,
    );
    b.switch_to_block(ok);
    b.ret(S);
    b.switch_to_block(err);
    b.propagate_error(None, S);
    b.switch_to_block(cancel);
    b.propagate_cancel(S);

    m.add_function(b.finish());
    let mut echo = MirBuilder::new_function(
        FuncId::new(2),
        "echo",
        vec![(None, MirType::String, S)],
        MirType::String,
        S,
    );
    echo.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::move_local(LocalId::new(1))),
        S,
    );
    echo.ret(S);
    m.add_function(echo.finish());
    let stats = run_module_pipeline(&mut m).expect("the old claim is already gone");
    assert_eq!(stats.arc.replacements_ordered, 0);
    assert_eq!(
        drop_blocks(&m.functions[SENDER], alias),
        [BlockId::ENTRY, ok]
    );
}

#[test]
fn an_explicit_second_release_after_publication_is_still_an_error() {
    let (mut m, mut b, alias) = sender();
    let done = b.new_block();
    b.assign(alias, Rvalue::Use(Operand::const_str("message")), S);
    send_and_retire(&mut b, alias, done);
    b.switch_to_block(done);
    b.rc_dec(alias, false, S);
    b.ret(S);

    m.add_function(b.finish());
    let errors = run_module_pipeline(&mut m).expect_err("duplicate release");
    assert!(errors.iter().any(|e| e.block == done
        && e.kind == finch_mir::VerifyErrorKind::UninitializedRead { local: alias }));
}

#[test]
fn loop_backedge_preserves_the_drop_before_each_publication() {
    let (mut m, mut b, alias) = sender();
    let init = b.new_block();
    let send = b.new_block();
    let again = b.new_block();
    let done = b.new_block();
    b.goto(init, S);
    b.switch_to_block(init);
    b.assign(alias, Rvalue::Use(Operand::const_str("message")), S);
    b.goto(send, S);
    b.switch_to_block(send);
    send_and_retire(&mut b, alias, again);
    b.switch_to_block(again);
    b.switch_int(
        Operand::copy_local(LocalId::new(2)),
        vec![(1, init)],
        done,
        S,
    );
    b.switch_to_block(done);
    b.ret(S);

    m.add_function(b.finish());
    let stats = run_module_pipeline(&mut m).expect("each iteration retires its alias");
    assert_eq!(drop_blocks(&m.functions[SENDER], alias), [send]);
    assert_eq!(stats.arc.drop_flags_materialized, 0);
}

#[test]
fn bypassing_a_handoff_keeps_the_unsent_alias_live_at_the_join() {
    let (mut m, mut b, alias) = sender();
    let send = b.new_block();
    let done = b.new_block();
    b.assign(alias, Rvalue::Use(Operand::const_str("message")), S);
    b.switch_int(
        Operand::copy_local(LocalId::new(2)),
        vec![(1, send)],
        done,
        S,
    );
    b.switch_to_block(send);
    send_and_retire(&mut b, alias, done);
    b.switch_to_block(done);
    b.ret(S);

    m.add_function(b.finish());
    let stats = run_module_pipeline(&mut m).expect("only the bypass still needs cleanup");
    let f = &m.functions[SENDER];
    assert_eq!(stats.arc.drop_flags_materialized, 1);
    let TerminatorKind::SwitchInt { discr, targets, .. } = &f.blocks[done.index()]
        .terminator
        .as_ref()
        .expect("guarded cleanup")
        .kind
    else {
        panic!("expected an exit drop flag");
    };
    assert_eq!(drop_blocks(f, alias), [send, targets[0].1]);
    // A conditional release at the join only works if the publishing path
    // clears this exact flag before draining its suspect buffer.
    let statements = &f.blocks[send.index()].statements;
    let [.., release, end, disarm, drain] = statements.as_slice() else {
        panic!("the send block is missing its publication barriers");
    };
    assert!(
        matches!(&release.kind, StatementKind::RcDec { place, cyclic: false } if place == &Place::local(alias))
    );
    assert!(matches!(end.kind, StatementKind::StorageDead(id) if id == alias));
    assert!(matches!(&disarm.kind, StatementKind::Assign {
        dest, value: Rvalue::Use(Operand::Const(finch_mir::MirConst::Bool(false)))
    } if discr.place() == Some(dest)));
    assert!(matches!(drain.kind, StatementKind::FlushSuspects));
}

#[test]
fn conditional_replacement_keeps_the_handoff_with_the_send() {
    let mut m = MirModule::new("conditional_send");
    add_child(&mut m);
    let mut b = MirBuilder::new_function(
        m.next_func_id(),
        "send",
        vec![(None, MirType::Bool, S), (None, MirType::RawPtr, S)],
        MirType::Void,
        S,
    );
    let value = b.new_local(MirType::String, true, None, S);
    let init = b.new_block();
    let join = b.new_block();
    let done = b.new_block();
    let cancelled = b.new_block();
    b.switch_int(
        Operand::copy_local(LocalId::new(1)),
        vec![(1, init)],
        join,
        S,
    );
    b.switch_to_block(init);
    b.assign(value, Rvalue::Use(Operand::const_str("old")), S);
    b.goto(join, S);
    b.switch_to_block(join);
    // Replacing a maybe-initialized string splits this block to guard its drop.
    b.assign(value, Rvalue::Use(Operand::const_str("new")), S);
    b.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(2)),
            Operand::Const(MirConst::FnPtr(CHILD)),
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
                aliases: vec![],
                relies_on_drain: true,
            }],
        }),
        S,
    );
    b.switch_to_block(cancelled);
    b.propagate_cancel(S);
    b.switch_to_block(done);
    b.ret(S);
    m.add_function(b.finish());

    let stats = run_module_pipeline(&mut m).expect("guarded replacement must preserve handoff");
    assert_eq!(stats.handoff.flushes_inserted, 1);
    let send = m.functions[SENDER].blocks.iter().find(|bb| matches!(
        bb.terminator.as_ref().map(|t| &t.kind),
        Some(TerminatorKind::Call { callee, .. }) if callee.runtime_name() == Some(symbols::RT_SCOPE_SPAWN)
    )).expect("send");
    assert_ne!(send.id, join);
    assert!(
        send.statements
            .iter()
            .any(|s| matches!(s.kind, StatementKind::FlushSuspects))
    );
}

#[test]
fn actor_fields_are_published_by_the_module_pipeline() {
    let mut m = MirModule::new("actors");
    let state = m.add_class(
        "Draft",
        vec![FieldDef::mutable("body", MirType::String)],
        false,
        false,
        false,
        false,
        ClassKind::User,
        S,
    );
    let actor = m.add_class(
        "Inbox",
        vec![
            FieldDef::mutable("message", MirType::String),
            FieldDef::mutable("count", MirType::i64()),
            FieldDef::immutable("draft", MirType::Class(state)),
        ],
        false,
        false,
        false,
        true,
        ClassKind::Actor,
        S,
    );
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "init",
        vec![(None, MirType::Class(state), S)],
        MirType::Class(actor),
        S,
    );
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::AllocClass {
            class_id: actor,
            fields: vec![
                Operand::const_str("hello"),
                Operand::const_i64(0),
                Operand::move_local(LocalId::new(1)),
            ],
        },
        S,
    );
    b.ret(S);
    m.add_function(b.finish());
    run_module_pipeline(&mut m).expect("actor in module");
    let statements = &m.functions[0].blocks[0].statements;
    // Flush the caller's candidates before changing any reference counts.
    // An aliased string needs a shared count. The private Draft must stay
    // local, while any strings reachable through it may still be aliased.
    let dest = Place::local(LocalId::RETURN_PLACE);
    let barriers: Vec<_> = statements
        .iter()
        .map(|s| &s.kind)
        .filter(|kind| {
            matches!(
                kind,
                StatementKind::FlushSuspects
                    | StatementKind::MakeShared(_)
                    | StatementKind::MakeSharedLeaves(_)
            )
        })
        .collect();
    assert_eq!(
        barriers,
        [
            &StatementKind::FlushSuspects,
            &StatementKind::MakeShared(dest.clone().class_field(0)),
            &StatementKind::MakeSharedLeaves(dest.class_field(2)),
        ]
    );
}

#[test]
fn recursive_call_borrows_its_own_storage_parameter() {
    let mut m = MirModule::new("storage");
    let mutex = m.add_class(
        "Mutex",
        vec![],
        false,
        false,
        false,
        true,
        ClassKind::MutexStorage,
        S,
    );
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "again",
        vec![(None, MirType::Class(mutex), S)],
        MirType::Void,
        S,
    );
    let arg = LocalId::new(1);
    b.func_mut().borrowed_params.insert(arg);
    let done = b.new_block();
    b.call(
        MirCallee::Direct(FuncId::new(0)),
        vec![Operand::copy_local(arg)],
        None,
        done,
        None,
        None,
        false,
        S,
    );
    b.switch_to_block(done);
    b.ret(S);
    m.add_function(b.finish());
    let stats = run_module_pipeline(&mut m).expect("recursive borrow");
    assert_eq!(stats.arc.rc_incs_inserted, 0);
    assert_eq!(stats.arc.rc_decs_inserted, 0);
}
