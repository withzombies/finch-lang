//! Negative MIR verifier test suite covering formal invariants for
//! `guide/src/isolation-and-sending.md`, `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`,
//! and `guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`
//! (internal verifier invariants in historical design archive `book/mir.md`,
//! `book/memory.md`, `book/handoff.md`, `book/plan.md`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_mir::{
    AggregateKind, ClassKind, EnumShape, EnumVariantDef, FieldDef, FuncId, HandoffArg, HandoffMeta,
    HandoffMode, LocalId, MirBuilder, MirCallee, MirConst, MirModule, MirType, Operand, Place,
    Rvalue, ScopeId, VerifyErrorKind, verify_function, verify_module,
};

/// Add the entry of a `par let` child that takes `capture` after its scope.
fn child_taking(m: &mut MirModule, capture: MirType) -> FuncId {
    let mut child = MirBuilder::new_function(
        m.next_func_id(),
        "child",
        vec![
            (None, MirType::RawPtr, Span::DUMMY),
            (None, capture, Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    child.ret(Span::DUMMY);
    m.add_function(child.finish())
}

fn assert_rejects(module: &MirModule, func: &finch_mir::MirFunction, expected: VerifyErrorKind) {
    let errs = verify_function(module, func)
        .expect_err("negative MIR fixture MUST be rejected by formal verifier");
    assert!(
        errs.iter().any(|e| e.kind == expected),
        "expected {expected:?}, got: {errs:#?}"
    );
}

#[test]
fn the_process_entry_must_exist_and_be_callable_with_no_arguments() {
    let mut module = MirModule::new("bad_entry");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "main",
        vec![(Some("n".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(LocalId::new(1))),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);
    let helper = module.add_function(b.finish());
    verify_module(&module).expect("a library helper can accept a parameter");
    for (entry, reason) in [
        (helper, "must take no arguments"),
        (module.next_func_id(), "does not reference a function"),
    ] {
        module.entry_fn = Some(entry);
        let errors = verify_module(&module).expect_err("invalid entry");
        assert!(
            errors.iter().any(|e| e.message.contains(reason)),
            "{errors:?}"
        );
    }
}

#[test]
fn reject_uninitialized_read_and_conditional_init_read() {
    let m = MirModule::new("neg_uninit");

    // 1. Direct read of uninitialized local `_1`.
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "read_uninit",
        vec![],
        MirType::i64(),
        Span::DUMMY,
    );
    let x = b.new_local(MirType::i64(), false, Some("x".into()), Span::DUMMY);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(x)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b.finish(),
        VerifyErrorKind::UninitializedRead { local: x },
    );

    // 2. Read of local initialized on only one diamond branch.
    let mut b2 = MirBuilder::new_function(
        FuncId::new(1),
        "read_maybe_init",
        vec![(Some("cond".into()), MirType::Bool, Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    let y = b2.new_local(MirType::i64(), false, Some("y".into()), Span::DUMMY);
    let bb_then = b2.new_block();
    let bb_join = b2.new_block();
    b2.switch_int(
        Operand::copy_local(LocalId::new(1)),
        vec![(1, bb_then)],
        bb_join,
        Span::DUMMY,
    );
    b2.switch_to_block(bb_then);
    b2.assign(y, Rvalue::Use(Operand::const_i64(7)), Span::DUMMY);
    b2.goto(bb_join, Span::DUMMY);
    b2.switch_to_block(bb_join);
    b2.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(y)),
        Span::DUMMY,
    );
    b2.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b2.finish(),
        VerifyErrorKind::UninitializedRead { local: y },
    );
}

#[test]
fn reject_post_move_read_and_double_drop_on_error_path() {
    let m = MirModule::new("neg_post_move");

    // 1. Post-move read: Move(_1) then Copy(_1).
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "post_move_read",
        vec![(Some("s".into()), MirType::String, Span::DUMMY)],
        MirType::String,
        Span::DUMMY,
    );
    let tmp = b.new_temp(MirType::String, None, Span::DUMMY);
    b.assign(
        tmp,
        Rvalue::Use(Operand::move_local(LocalId::new(1))),
        Span::DUMMY,
    );
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(LocalId::new(1))),
        Span::DUMMY,
    );
    b.rc_dec(tmp, false, Span::DUMMY);
    b.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b.finish(),
        VerifyErrorKind::PostMoveUse {
            local: LocalId::new(1),
        },
    );

    // 2. Duplicate error-path drop (historical design archive `book/handoff.md`): `Move(_1)` into call,
    //    then `RcDec(_1)` on error path!
    let mut b2 = MirBuilder::new_function(
        FuncId::new(1),
        "duplicate_error_drop",
        vec![(Some("msg".into()), MirType::String, Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok = b2.new_block();
    let bb_err = b2.new_block();
    b2.call(
        MirCallee::runtime(symbols::RT_PRINT_STR),
        vec![Operand::move_local(LocalId::new(1))],
        None,
        bb_ok,
        Some(bb_err),
        None,
        false,
        Span::DUMMY,
    );
    b2.switch_to_block(bb_ok);
    b2.ret(Span::DUMMY);
    b2.switch_to_block(bb_err);
    b2.rc_dec(LocalId::new(1), false, Span::DUMMY);
    b2.propagate_error(None, Span::DUMMY);
    assert_rejects(
        &m,
        &b2.finish(),
        VerifyErrorKind::PostMoveUse {
            local: LocalId::new(1),
        },
    );
}

#[test]
fn reject_leaked_arc_local_on_return_error_cancel_and_storage_dead() {
    let m = MirModule::new("neg_leaks");

    // 1. Leak on Return
    let mut b_ret = MirBuilder::new_function(
        FuncId::new(0),
        "leak_on_return",
        vec![(Some("s".into()), MirType::String, Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    b_ret.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b_ret.finish(),
        VerifyErrorKind::LeakedArcLocal {
            local: LocalId::new(1),
        },
    );

    // 2. Leak on PropagateError
    let mut b_err = MirBuilder::new_function(
        FuncId::new(1),
        "leak_on_error",
        vec![(Some("s".into()), MirType::String, Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    b_err.propagate_error(None, Span::DUMMY);
    assert_rejects(
        &m,
        &b_err.finish(),
        VerifyErrorKind::LeakedArcLocal {
            local: LocalId::new(1),
        },
    );

    // 3. Leak on PropagateCancel
    let mut b_can = MirBuilder::new_function(
        FuncId::new(2),
        "leak_on_cancel",
        vec![(Some("s".into()), MirType::String, Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    b_can.propagate_cancel(Span::DUMMY);
    assert_rejects(
        &m,
        &b_can.finish(),
        VerifyErrorKind::LeakedArcLocal {
            local: LocalId::new(1),
        },
    );

    // 4. StorageDead on live owned ARC local without releasing it first
    let mut b_sd = MirBuilder::new_function(
        FuncId::new(3),
        "storage_dead_leak",
        vec![(Some("s".into()), MirType::String, Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    b_sd.storage_dead(LocalId::new(1), Span::DUMMY);
    b_sd.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b_sd.finish(),
        VerifyErrorKind::LeakedArcLocal {
            local: LocalId::new(1),
        },
    );
}

#[test]
fn reject_uninitialized_return_slot_and_unbalanced_cancel_mask() {
    let m = MirModule::new("neg_return_mask");

    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "missing_return_val",
        vec![],
        MirType::i64(),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);
    assert_rejects(&m, &b.finish(), VerifyErrorKind::UninitializedReturnSlot);

    let mut b_mask = MirBuilder::new_function(
        FuncId::new(1),
        "leaked_cancel_mask",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b_mask.set_cancel_mask(true, Span::DUMMY);
    b_mask.ret(Span::DUMMY);
    assert_rejects(&m, &b_mask.finish(), VerifyErrorKind::UnbalancedCancelMask);

    let mut b_key = MirBuilder::new_function(
        FuncId::new(1),
        "leaked_key_callback",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b_key.set_key_callback(true, Span::DUMMY);
    b_key.ret(Span::DUMMY);
    assert_rejects(&m, &b_key.finish(), VerifyErrorKind::UnbalancedCancelMask);
}

#[test]
fn reject_unconsumed_double_arm_double_consume_exit_action_and_undrained_scope() {
    let m = MirModule::new("neg_exit_scope");

    // 1. Unconsumed armed ExitAction
    let mut b1 = MirBuilder::new_function(
        FuncId::new(0),
        "unconsumed_exit",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    let act = b1
        .func_mut()
        .add_exit_action(ScopeId::ROOT, None, Span::DUMMY);
    b1.arm_exit_action(act, Span::DUMMY);
    b1.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b1.finish(),
        VerifyErrorKind::UnconsumedExitAction { action: act },
    );

    // 2. Double arm
    let mut b2 = MirBuilder::new_function(
        FuncId::new(1),
        "double_arm",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    let act2 = b2
        .func_mut()
        .add_exit_action(ScopeId::ROOT, None, Span::DUMMY);
    b2.arm_exit_action(act2, Span::DUMMY);
    b2.arm_exit_action(act2, Span::DUMMY);
    b2.consume_exit_action(act2, Span::DUMMY);
    b2.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b2.finish(),
        VerifyErrorKind::DoubleArmExitAction { action: act2 },
    );

    // 3. Double consume (invoking onExit twice on same path!)
    let mut b3 = MirBuilder::new_function(
        FuncId::new(2),
        "double_consume",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    let act3 = b3
        .func_mut()
        .add_exit_action(ScopeId::ROOT, None, Span::DUMMY);
    b3.arm_exit_action(act3, Span::DUMMY);
    b3.consume_exit_action(act3, Span::DUMMY);
    b3.consume_exit_action(act3, Span::DUMMY);
    b3.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b3.finish(),
        VerifyErrorKind::ConsumeUnarmedExitAction { action: act3 },
    );

    // 4. Undrained child scope
    let mut b4 = MirBuilder::new_function(
        FuncId::new(3),
        "undrained_scope",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    let sc = b4.new_temp(MirType::RawPtr, Some("sc".into()), Span::DUMMY);
    let bb_after = b4.new_block();
    b4.call(
        MirCallee::runtime(symbols::RT_SCOPE_BEGIN),
        vec![Operand::NULL],
        Some(Place::local(sc)),
        bb_after,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b4.switch_to_block(bb_after);
    b4.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b4.finish(),
        VerifyErrorKind::UndrainedChildScope { scope_local: sc },
    );
}

#[test]
fn scheduler_calls_must_separate_cancellation_from_normal_return() {
    let m = MirModule::new("scheduler_edges");
    for symbol in [
        symbols::RT_POLL_CHECK,
        symbols::RT_YIELD_NOW,
        symbols::RT_SLEEP_MS,
    ] {
        let mut b =
            MirBuilder::new_function(FuncId::new(0), "wait", vec![], MirType::Void, Span::DUMMY);
        b.func_mut().is_cancellable = true;
        let mut args = vec![Operand::Const(finch_mir::MirConst::NullPtr)];
        if symbol == symbols::RT_SLEEP_MS {
            args.push(Operand::const_i64(1));
        }
        let ok = b.new_block();
        let cancelled = b.new_block();
        b.call(
            MirCallee::runtime(symbol),
            args,
            None,
            ok,
            None,
            Some(cancelled),
            false,
            Span::DUMMY,
        );
        b.switch_to_block(ok);
        b.ret(Span::DUMMY);
        b.switch_to_block(cancelled);
        b.propagate_cancel(Span::DUMMY);
        let mut func = b.finish();
        verify_function(&m, &func).expect("the scheduler can stop a task at this call");

        for edge in [None, Some(ok)] {
            let entry = func.blocks[0].terminator.as_mut().unwrap();
            let finch_mir::TerminatorKind::Call { cancel, .. } = &mut entry.kind else {
                unreachable!()
            };
            *cancel = edge;
            assert_rejects(
                &m,
                &func,
                VerifyErrorKind::InvalidStructure(format!(
                    "{symbol} requires a cancellation edge distinct from normal return"
                )),
            );
        }
    }
}

#[test]
fn reject_poll_between_committed_grant_and_arm_exit_action() {
    // `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit` (historical design archive `book/plan.md`): Reject MIR with a cancellation poll / edge that
    // abandons a committed grant before arming cleanup!
    let mut m = MirModule::new("neg_grant_poll");
    let sem_oid = m.add_opaque("Semaphore", true, true, false, false, false);

    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "poll_before_arm",
        vec![(
            Some("sem".into()),
            MirType::OpaqueHandle(sem_oid),
            Span::DUMMY,
        )],
        MirType::Void,
        Span::DUMMY,
    );
    let act = b
        .func_mut()
        .add_exit_action(ScopeId::ROOT, None, Span::DUMMY);
    let grant_bb = b.current_block();
    let bb_handoff = b.new_block();
    let bb_cancel = b.new_block();

    b.call(
        MirCallee::runtime(symbols::RT_SEMAPHORE_ACQUIRE),
        vec![Operand::copy_local(LocalId::new(1))],
        None,
        bb_handoff,
        None,
        Some(bb_cancel),
        true, // commits_grant!
        Span::DUMMY,
    );

    b.switch_to_block(bb_handoff);
    // BUG: PollCheck placed BEFORE ArmExitAction!
    b.poll_check(Span::DUMMY);
    b.arm_exit_action(act, Span::DUMMY);
    b.consume_exit_action(act, Span::DUMMY);
    b.ret(Span::DUMMY);

    b.switch_to_block(bb_cancel);
    b.propagate_cancel(Span::DUMMY);

    assert_rejects(
        &m,
        &b.finish(),
        VerifyErrorKind::PollBeforeArmingGrant {
            grant_block: grant_bb,
        },
    );
}

#[test]
fn reject_displaced_rc_dec_before_destination_write_completes() {
    // `guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop` (historical design archive: `book/memory.md#what-cleanup-sees-during-assignment`)
    let mut m = MirModule::new("neg_replacement_order");
    let token_cid = m.add_class(
        "Token",
        vec![],
        true,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );
    let opt_tok = m.add_enum(
        "Optional<Token>",
        vec![
            EnumVariantDef::new(0, "none", vec![]),
            EnumVariantDef::new(1, "some", vec![MirType::Class(token_cid)]),
        ],
        false,
        false,
        false,
        Span::DUMMY,
    );
    m.set_enum_shape(opt_tok, EnumShape::Optional);
    let state_sid = m.add_struct(
        "ScreenState",
        vec![
            FieldDef::immutable("version", MirType::i64()),
            FieldDef::immutable("token", MirType::Enum(opt_tok)),
        ],
        false,
        false,
        false,
        Span::DUMMY,
    );
    let screen_cid = m.add_class(
        "Screen",
        vec![FieldDef::mutable("state", MirType::Struct(state_sid))],
        false,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    let state_place = Place::local(LocalId::new(1)).class_field(0);

    // Case 1: Stash `_old = Copy(screen->state)`, then `RcDec(_old)` BEFORE writing `screen->state`!
    let mut b1 = MirBuilder::new_function(
        FuncId::new(0),
        "bad_stash_then_release_before_write",
        vec![(
            Some("screen".into()),
            MirType::Class(screen_cid),
            Span::DUMMY,
        )],
        MirType::Void,
        Span::DUMMY,
    );
    let old = b1.new_temp(MirType::Struct(state_sid), Some("old".into()), Span::DUMMY);
    let none = b1.new_temp(MirType::Enum(opt_tok), None, Span::DUMMY);
    b1.assign(
        none,
        Rvalue::Aggregate {
            kind: AggregateKind::Enum {
                enum_id: opt_tok,
                tag: 0,
            },
            operands: vec![],
        },
        Span::DUMMY,
    );
    b1.assign(
        old,
        Rvalue::Use(Operand::Copy(state_place.clone())),
        Span::DUMMY,
    );
    // BUG: RcDec(old) runs before `screen->state` is overwritten!
    b1.rc_dec(old, false, Span::DUMMY);
    b1.assign(
        state_place.clone(),
        Rvalue::Aggregate {
            kind: AggregateKind::Struct(state_sid),
            operands: vec![Operand::const_i64(2), Operand::move_local(none)],
        },
        Span::DUMMY,
    );
    b1.rc_dec(LocalId::new(1), false, Span::DUMMY);
    b1.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b1.finish(),
        VerifyErrorKind::DisplacedRcDecBeforeWriteComplete {
            place: state_place.clone(),
        },
    );

    // Case 2: Direct `RcDec(screen->state.token)` between field writes `version = 2` and `token = none`!
    let mut b2 = MirBuilder::new_function(
        FuncId::new(1),
        "bad_release_between_field_writes",
        vec![(
            Some("screen".into()),
            MirType::Class(screen_cid),
            Span::DUMMY,
        )],
        MirType::Void,
        Span::DUMMY,
    );
    let none2 = b2.new_temp(MirType::Enum(opt_tok), None, Span::DUMMY);
    b2.assign(
        none2,
        Rvalue::Aggregate {
            kind: AggregateKind::Enum {
                enum_id: opt_tok,
                tag: 0,
            },
            operands: vec![],
        },
        Span::DUMMY,
    );
    b2.assign(
        state_place.clone().field(0),
        Rvalue::Use(Operand::const_i64(2)),
        Span::DUMMY,
    );
    let tok_place = state_place.clone().field(1);
    // BUG: release old token BEFORE writing `screen->state.1 = none`!
    b2.rc_dec(tok_place.clone(), false, Span::DUMMY);
    b2.assign(
        tok_place.clone(),
        Rvalue::Use(Operand::move_local(none2)),
        Span::DUMMY,
    );
    b2.rc_dec(LocalId::new(1), false, Span::DUMMY);
    b2.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b2.finish(),
        VerifyErrorKind::DisplacedRcDecBeforeWriteComplete { place: tok_place },
    );
}

#[test]
fn reject_missing_flush_late_cyclic_rc_dec_and_live_alias_at_handoff() {
    // Negative IR fixtures (`guide/src/isolation-and-sending.md#sender-side-alias-invalidation`; historical design archive: `book/handoff.md`)!
    let mut m = MirModule::new("neg_handoff");
    let node_cid = m.add_class(
        "Node",
        vec![FieldDef::immutable("name", MirType::String)],
        false,
        true,
        true,
        false,
        ClassKind::User,
        Span::DUMMY,
    );
    let node_child = child_taking(&mut m, MirType::Class(node_cid));
    let text_child = child_taking(&mut m, MirType::String);

    // Fixture 1: Missing `FlushSuspects` before sending cyclic `Node`!
    let mut b1 = MirBuilder::new_function(
        m.next_func_id(),
        "missing_flush",
        vec![
            (Some("scope".into()), MirType::RawPtr, Span::DUMMY),
            (Some("a".into()), MirType::Class(node_cid), Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok1 = b1.new_block();
    b1.make_shared_leaves(LocalId::new(2), Span::DUMMY);
    let bb_ok1_cancelled = b1.new_block();
    b1.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(node_child)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok1,
        None,
        Some(bb_ok1_cancelled),
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 2,
                mode: HandoffMode::Transfer,
                aliases: vec![],
                relies_on_drain: false,
            }],
        }),
        Span::DUMMY,
    );
    b1.switch_to_block(bb_ok1_cancelled);
    b1.propagate_cancel(Span::DUMMY);
    b1.switch_to_block(bb_ok1);
    b1.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b1.finish(),
        VerifyErrorKind::MissingFlushSuspects { arg_index: 2 },
    );

    // Fixture 2: Candidate-producing `RcDec(b, cyclic=true)` inserted AFTER `FlushSuspects` before send!
    let mut b2 = MirBuilder::new_function(
        m.next_func_id(),
        "late_cyclic_rc_dec_after_flush",
        vec![
            (Some("scope".into()), MirType::RawPtr, Span::DUMMY),
            (Some("a".into()), MirType::Class(node_cid), Span::DUMMY),
            (Some("b".into()), MirType::Class(node_cid), Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok2 = b2.new_block();
    b2.flush_suspects(Span::DUMMY);
    // BUG: cyclic RcDec after FlushSuspects can repopulate suspect buffer!
    b2.rc_dec(LocalId::new(3), true, Span::DUMMY);
    b2.storage_dead(LocalId::new(3), Span::DUMMY);
    b2.make_shared_leaves(LocalId::new(2), Span::DUMMY);
    let bb_ok2_cancelled = b2.new_block();
    b2.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(node_child)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok2,
        None,
        Some(bb_ok2_cancelled),
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 2,
                mode: HandoffMode::Transfer,
                aliases: vec![LocalId::new(3)],
                relies_on_drain: false,
            }],
        }),
        Span::DUMMY,
    );
    b2.switch_to_block(bb_ok2_cancelled);
    b2.propagate_cancel(Span::DUMMY);
    b2.switch_to_block(bb_ok2);
    b2.ret(Span::DUMMY);
    assert_rejects(&m, &b2.finish(), VerifyErrorKind::EffectAfterFlushSuspects);

    // Fixture 3: Live sender-side alias `b` not retired before send!
    let mut b3 = MirBuilder::new_function(
        m.next_func_id(),
        "live_alias_at_handoff",
        vec![
            (Some("scope".into()), MirType::RawPtr, Span::DUMMY),
            (Some("a".into()), MirType::Class(node_cid), Span::DUMMY),
            (Some("b".into()), MirType::Class(node_cid), Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok3 = b3.new_block();
    b3.flush_suspects(Span::DUMMY);
    b3.make_shared_leaves(LocalId::new(2), Span::DUMMY);
    let bb_ok3_cancelled = b3.new_block();
    b3.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(node_child)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok3,
        None,
        Some(bb_ok3_cancelled),
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 2,
                mode: HandoffMode::Transfer,
                aliases: vec![LocalId::new(3)],
                relies_on_drain: false,
            }],
        }),
        Span::DUMMY,
    );
    b3.switch_to_block(bb_ok3_cancelled);
    b3.propagate_cancel(Span::DUMMY);
    b3.switch_to_block(bb_ok3);
    b3.rc_dec(LocalId::new(3), true, Span::DUMMY);
    b3.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b3.finish(),
        VerifyErrorKind::LiveAliasAtHandoff {
            alias: LocalId::new(3),
        },
    );

    // Fixture 4: `PollCheck` inserted AFTER `FlushSuspects` before send!
    let mut b4 = MirBuilder::new_function(
        m.next_func_id(),
        "poll_after_flush_before_send",
        vec![
            (Some("scope".into()), MirType::RawPtr, Span::DUMMY),
            (Some("a".into()), MirType::Class(node_cid), Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok4 = b4.new_block();
    b4.flush_suspects(Span::DUMMY);
    b4.poll_check(Span::DUMMY);
    b4.make_shared_leaves(LocalId::new(2), Span::DUMMY);
    let bb_ok4_cancelled = b4.new_block();
    b4.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(node_child)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok4,
        None,
        Some(bb_ok4_cancelled),
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 2,
                mode: HandoffMode::Transfer,
                aliases: vec![],
                relies_on_drain: false,
            }],
        }),
        Span::DUMMY,
    );
    b4.switch_to_block(bb_ok4_cancelled);
    b4.propagate_cancel(Span::DUMMY);
    b4.switch_to_block(bb_ok4);
    b4.ret(Span::DUMMY);
    assert_rejects(&m, &b4.finish(), VerifyErrorKind::EffectAfterFlushSuspects);

    // Fixture 5: Missing `FlushSuspects` on acyclic buffer with `relies_on_drain = true`!
    let mut b5 = MirBuilder::new_function(
        m.next_func_id(),
        "missing_flush_relies_on_drain",
        vec![
            (Some("scope".into()), MirType::RawPtr, Span::DUMMY),
            (Some("buf".into()), MirType::String, Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok5 = b5.new_block();
    let bb_ok5_cancelled = b5.new_block();
    b5.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(text_child)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok5,
        None,
        Some(bb_ok5_cancelled),
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 2,
                mode: HandoffMode::Transfer,
                aliases: vec![],
                relies_on_drain: true,
            }],
        }),
        Span::DUMMY,
    );
    b5.switch_to_block(bb_ok5_cancelled);
    b5.propagate_cancel(Span::DUMMY);
    b5.switch_to_block(bb_ok5);
    b5.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b5.finish(),
        VerifyErrorKind::MissingFlushSuspects { arg_index: 2 },
    );
}

#[test]
fn calls_distinguish_a_discard_from_an_explicit_void_slot() {
    let span = Span::DUMMY;
    let mut m = MirModule::new("direct_result");
    let cursor = m.add_class(
        "Cursor",
        vec![],
        false,
        false,
        false,
        false,
        ClassKind::User,
        span,
    );
    let mut iter = MirBuilder::new_function(
        m.next_func_id(),
        "iter",
        vec![],
        MirType::Class(cursor),
        span,
    );
    iter.assign(
        LocalId::RETURN_PLACE,
        Rvalue::AllocClass {
            class_id: cursor,
            fields: vec![],
        },
        span,
    );
    iter.ret(span);
    let iter_id = m.add_function(iter.finish());
    let mut count =
        MirBuilder::new_function(m.next_func_id(), "count", vec![], MirType::i64(), span);
    count.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::const_i64(1)),
        span,
    );
    count.ret(span);
    let count_id = m.add_function(count.finish());
    let table = m.add_witness_table(
        "methods",
        finch_mir::TraitId::new(0),
        MirType::Class(cursor),
        vec![count_id, iter_id],
        finch_abi::TypeFlags::default(),
    );
    let caller = |callee, param: Option<MirType>, slot: Option<MirType>| {
        let params = param.into_iter().map(|ty| (None, ty, span)).collect();
        let mut b =
            MirBuilder::new_function(m.next_func_id(), "caller", params, MirType::Void, span);
        let ok = b.new_block();
        let dest = slot.map(|ty| Place::local(b.new_temp(ty, None, span)));
        b.call(callee, vec![], dest, ok, None, None, false, span);
        b.switch_to_block(ok);
        b.ret(span);
        b.finish()
    };
    let count = MirCallee::Direct(count_id);
    verify_function(&m, &caller(count.clone(), None, None))
        .expect("a scalar result can be ignored");
    verify_function(&m, &caller(count, None, Some(MirType::i64()))).expect("matching result slot");

    let target = Place::local(LocalId::new(1));
    let ret = Box::new(MirType::Class(cursor));
    let closure = MirType::Closure {
        params: vec![],
        ret: ret.clone(),
        is_send: false,
    };
    let pointer = MirType::FnPtr {
        params: vec![],
        ret,
    };
    for (callee, param, slot) in [
        (MirCallee::Direct(iter_id), None, MirType::Void),
        (MirCallee::Direct(iter_id), None, MirType::i64()),
        (MirCallee::Witness { table, slot: 1 }, None, MirType::Void),
        (
            MirCallee::Closure(target.clone()),
            Some(closure),
            MirType::Void,
        ),
        (MirCallee::FnPtr(target), Some(pointer), MirType::Void),
    ] {
        let errors = verify_function(&m, &caller(callee, param, Some(slot)))
            .expect_err("a returned cursor needs a cursor slot");
        assert!(
            errors
                .iter()
                .any(|e| matches!(&e.kind, VerifyErrorKind::InvalidStructure(s) if s.contains("returns `Cursor`"))),
            "{errors:#?}"
        );
    }
}

#[test]
fn reject_structural_errors_missing_terminator_oob_block_and_bad_projection() {
    let m = MirModule::new("neg_struct");

    // 1. Missing terminator
    let b1 = MirBuilder::new_function(
        FuncId::new(0),
        "no_term",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    let errs1 = verify_function(&m, &b1.finish()).expect_err("missing terminator must fail");
    assert!(matches!(
        errs1[0].kind,
        VerifyErrorKind::InvalidStructure(_)
    ));

    // 2. Out-of-bounds goto target
    let mut b2 =
        MirBuilder::new_function(FuncId::new(1), "oob_bb", vec![], MirType::Void, Span::DUMMY);
    b2.goto(finch_mir::BlockId::new(99), Span::DUMMY);
    let errs2 = verify_function(&m, &b2.finish()).expect_err("oob block target must fail");
    assert!(matches!(
        errs2[0].kind,
        VerifyErrorKind::InvalidStructure(_)
    ));

    // 3. Invalid field projection on Int
    let mut b3 = MirBuilder::new_function(
        FuncId::new(2),
        "bad_proj",
        vec![(Some("n".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b3.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::Copy(Place::local(LocalId::new(1)).field(0))),
        Span::DUMMY,
    );
    b3.ret(Span::DUMMY);
    let errs3 = verify_function(&m, &b3.finish()).expect_err("invalid projection must fail");
    assert!(matches!(
        errs3[0].kind,
        VerifyErrorKind::InvalidStructure(_)
    ));
}

#[test]
fn reject_releasing_or_returning_borrowed_storage() {
    let mut module = MirModule::new("borrow");
    let ty = MirType::Class(module.add_class(
        "MutexBox",
        vec![FieldDef::mutable("value", MirType::i64())],
        false,
        false,
        false,
        true,
        ClassKind::MutexStorage,
        Span::DUMMY,
    ));
    let lock = LocalId::new(1);
    for release in [false, true] {
        let mut builder = MirBuilder::new_function(
            FuncId::new(0),
            "bad",
            vec![(Some("lock".into()), ty.clone(), Span::DUMMY)],
            if release { MirType::Void } else { ty.clone() },
            Span::DUMMY,
        );
        builder.func_mut().borrowed_params.insert(lock);
        if release {
            builder.rc_dec(Place::local(lock), false, Span::DUMMY);
        } else {
            // A temporary pin cannot turn a borrow into an owned return.
            let temp = builder.new_temp(ty.clone(), None, Span::DUMMY);
            builder.assign(temp, Rvalue::Use(Operand::copy_local(lock)), Span::DUMMY);
            builder.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Use(Operand::move_local(temp)),
                Span::DUMMY,
            );
        }
        builder.ret(Span::DUMMY);
        let issues =
            verify_function(&module, &builder.finish()).expect_err("borrow must not escape");
        assert!(
            issues
                .iter()
                .any(|e| matches!(e.kind, VerifyErrorKind::InvalidStorageBorrow { .. })),
            "{issues:?}"
        );
    }
}

#[test]
fn buffer_identity_borrows_only_initialized_buffers() {
    let module = MirModule::new("array_handles");
    let span = Span::DUMMY;
    for ty in [
        MirType::array(MirType::i64()),
        MirType::String,
        MirType::i64(),
    ] {
        let mut b =
            MirBuilder::new_function(FuncId::new(0), "handles", vec![], MirType::Bool, span);
        let a = b.new_local(ty.clone(), false, None, span);
        let b_slot = b.new_local(ty.clone(), false, None, span);
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::SameBuffer(Place::local(a), Place::local(b_slot)),
            span,
        );
        b.ret(span);
        let function = b.finish();
        if ty == MirType::i64() {
            let errors = verify_function(&module, &function).unwrap_err();
            assert!(errors.iter().any(|e| matches!(&e.kind, VerifyErrorKind::InvalidStructure(s) if s.contains("SameBuffer"))));
        } else {
            for local in [a, b_slot] {
                assert_rejects(
                    &module,
                    &function,
                    VerifyErrorKind::UninitializedRead { local },
                );
            }
        }
    }
}

#[test]
fn cannot_read_a_void_temporary_as_a_cursor() {
    let span = Span::DUMMY;
    let mut m = MirModule::new("lost_cursor");
    let id = m.add_class(
        "Cursor",
        vec![],
        false,
        false,
        false,
        false,
        ClassKind::User,
        span,
    );
    let mut b =
        MirBuilder::new_function(m.next_func_id(), "next", vec![], MirType::Class(id), span);
    let slot = b.new_temp(MirType::Void, None, span);
    b.assign(slot, Rvalue::Use(Operand::const_void()), span);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::move_local(slot)),
        span,
    );
    b.ret(span);
    let errors = verify_function(&m, &b.finish()).expect_err("Void read as cursor");
    assert!(
        errors.iter().any(|e| e.message.contains("class slot")),
        "{errors:?}"
    );
}

/// A function without a result once stored the value of its last call in the
/// return slot. No later release can find it there.
#[test]
fn a_void_slot_cannot_swallow_an_owned_value() {
    let span = Span::DUMMY;
    let m = MirModule::new("lost_value");
    let mut b = MirBuilder::new_function(m.next_func_id(), "run", vec![], MirType::Void, span);
    let items = b.new_temp(MirType::array(MirType::i64()), None, span);
    let empty = Rvalue::Aggregate {
        kind: AggregateKind::Array(MirType::i64()),
        operands: vec![],
    };
    b.assign(items, empty, span);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::move_local(items)),
        span,
    );
    b.ret(span);
    let errors = verify_function(&m, &b.finish()).expect_err("lost array");
    assert!(
        errors
            .iter()
            .any(|e| e.message.contains("would lose a value")),
        "{errors:?}"
    );
}

/// The runtime publishes a shared object without looking at its fields, so a
/// wrong mark would let two tasks change a count that is not atomic.
#[test]
fn a_type_marked_as_send_holds_only_what_tasks_can_share() {
    let span = Span::DUMMY;
    let rejects = |kind: ClassKind, field: fn(MirType) -> FieldDef| {
        let mut m = MirModule::new("marks");
        let count = vec![FieldDef::mutable("n", MirType::i64())];
        let private = m.add_class(
            "Counter",
            count,
            false,
            false,
            false,
            false,
            ClassKind::User,
            span,
        );
        assert!(verify_module(&m).is_ok());
        let fields = vec![field(MirType::Class(private))];
        m.add_class("Hold", fields, false, false, false, true, kind, span);
        verify_module(&m).is_err()
    };
    let fixed: fn(MirType) -> FieldDef = |ty| FieldDef::immutable("value", ty);
    assert!(rejects(ClassKind::User, fixed));
    assert!(!rejects(ClassKind::Actor, fixed), "a turn protects it");

    let numbers: fn(MirType) -> FieldDef = |_| FieldDef::immutable("n", MirType::i64());
    assert!(!rejects(ClassKind::User, numbers));
    let changing: fn(MirType) -> FieldDef = |_| FieldDef::mutable("n", MirType::i64());
    assert!(rejects(ClassKind::User, changing));
    assert!(
        !rejects(ClassKind::MutexStorage, changing),
        "a lock protects it"
    );

    let mut m = MirModule::new("values");
    let raw = || FieldDef::immutable("at", MirType::RawPtr);
    m.add_struct("View", vec![raw()], true, false, false, span);
    let case = EnumVariantDef::new(0, "at", vec![MirType::RawPtr]);
    m.add_enum("Either", vec![case], true, false, false, span);
    let errors = verify_module(&m).expect_err("two values that hold an address");
    assert_eq!(errors.len(), 2, "{errors:?}");
}
