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
use finch_diagnostics::{DiagnosticBag, Span};
use finch_mir::{
    AggregateKind, ClassKind, EnumVariantDef, FieldDef, FuncId, HandoffArg, HandoffMeta,
    HandoffMode, LocalId, MirBuilder, MirCallee, MirModule, MirType, Operand, Place, Rvalue,
    ScopeId, VerifyErrorKind, verify_function, verify_function_diagnostics,
};

fn assert_rejects(module: &MirModule, func: &finch_mir::MirFunction, expected: VerifyErrorKind) {
    let errs = verify_function(module, func)
        .expect_err("negative MIR fixture MUST be rejected by formal verifier");
    assert!(
        errs.iter().any(|e| e.kind == expected),
        "expected {expected:?}, got: {errs:#?}"
    );
    let mut bag = DiagnosticBag::new();
    assert!(!verify_function_diagnostics(module, func, &mut bag));
    assert!(bag.has_errors());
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
        vec![],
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
fn reject_poll_between_committed_grant_and_arm_exit_action() {
    // `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit` (historical design archive `book/plan.md`): Reject MIR with a cancellation poll / edge that
    // abandons a committed grant before arming cleanup!
    let mut m = MirModule::new("neg_grant_poll");
    let sem_oid = m.add_opaque("Semaphore", false, true, false, false, false);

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
    let chan_oid = m.add_opaque("Channel<Node>", false, true, false, false, false);

    // Fixture 1: Missing `FlushSuspects` before sending cyclic `Node`!
    let mut b1 = MirBuilder::new_function(
        FuncId::new(0),
        "missing_flush",
        vec![
            (
                Some("ch".into()),
                MirType::OpaqueHandle(chan_oid),
                Span::DUMMY,
            ),
            (Some("a".into()), MirType::Class(node_cid), Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    b1.register_handoff_site(
        b1.current_block(),
        HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 1,
                mode: HandoffMode::Transfer,
                aliases: vec![],
                relies_on_drain: false,
            }],
        },
    );
    let bb_ok1 = b1.new_block();
    b1.make_shared_leaves(LocalId::new(2), Span::DUMMY);
    b1.call(
        MirCallee::runtime(symbols::RT_CHANNEL_SEND),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok1,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b1.switch_to_block(bb_ok1);
    b1.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b1.finish(),
        VerifyErrorKind::MissingFlushSuspects { arg_index: 1 },
    );

    // Fixture 2: Candidate-producing `RcDec(b, cyclic=true)` inserted AFTER `FlushSuspects` before send!
    let mut b2 = MirBuilder::new_function(
        FuncId::new(1),
        "late_cyclic_rc_dec_after_flush",
        vec![
            (
                Some("ch".into()),
                MirType::OpaqueHandle(chan_oid),
                Span::DUMMY,
            ),
            (Some("a".into()), MirType::Class(node_cid), Span::DUMMY),
            (Some("b".into()), MirType::Class(node_cid), Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    b2.register_handoff_site(
        b2.current_block(),
        HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 1,
                mode: HandoffMode::Transfer,
                aliases: vec![LocalId::new(3)],
                relies_on_drain: false,
            }],
        },
    );
    let bb_ok2 = b2.new_block();
    b2.flush_suspects(Span::DUMMY);
    // BUG: cyclic RcDec after FlushSuspects can repopulate suspect buffer!
    b2.rc_dec(LocalId::new(3), true, Span::DUMMY);
    b2.storage_dead(LocalId::new(3), Span::DUMMY);
    b2.make_shared_leaves(LocalId::new(2), Span::DUMMY);
    b2.call(
        MirCallee::runtime(symbols::RT_CHANNEL_SEND),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok2,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b2.switch_to_block(bb_ok2);
    b2.ret(Span::DUMMY);
    assert_rejects(&m, &b2.finish(), VerifyErrorKind::EffectAfterFlushSuspects);

    // Fixture 3: Live sender-side alias `b` not retired before send!
    let mut b3 = MirBuilder::new_function(
        FuncId::new(2),
        "live_alias_at_handoff",
        vec![
            (
                Some("ch".into()),
                MirType::OpaqueHandle(chan_oid),
                Span::DUMMY,
            ),
            (Some("a".into()), MirType::Class(node_cid), Span::DUMMY),
            (Some("b".into()), MirType::Class(node_cid), Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    b3.register_handoff_site(
        b3.current_block(),
        HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 1,
                mode: HandoffMode::Transfer,
                aliases: vec![LocalId::new(3)],
                relies_on_drain: false,
            }],
        },
    );
    let bb_ok3 = b3.new_block();
    b3.flush_suspects(Span::DUMMY);
    b3.make_shared_leaves(LocalId::new(2), Span::DUMMY);
    b3.call(
        MirCallee::runtime(symbols::RT_CHANNEL_SEND),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok3,
        None,
        None,
        false,
        Span::DUMMY,
    );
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
        FuncId::new(3),
        "poll_after_flush_before_send",
        vec![
            (
                Some("ch".into()),
                MirType::OpaqueHandle(chan_oid),
                Span::DUMMY,
            ),
            (Some("a".into()), MirType::Class(node_cid), Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    b4.register_handoff_site(
        b4.current_block(),
        HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 1,
                mode: HandoffMode::Transfer,
                aliases: vec![],
                relies_on_drain: false,
            }],
        },
    );
    let bb_ok4 = b4.new_block();
    b4.flush_suspects(Span::DUMMY);
    b4.poll_check(Span::DUMMY);
    b4.make_shared_leaves(LocalId::new(2), Span::DUMMY);
    b4.call(
        MirCallee::runtime(symbols::RT_CHANNEL_SEND),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok4,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b4.switch_to_block(bb_ok4);
    b4.ret(Span::DUMMY);
    assert_rejects(&m, &b4.finish(), VerifyErrorKind::EffectAfterFlushSuspects);

    // Fixture 5: Missing `FlushSuspects` on acyclic buffer with `relies_on_drain = true`!
    let mut b5 = MirBuilder::new_function(
        FuncId::new(4),
        "missing_flush_relies_on_drain",
        vec![
            (
                Some("ch".into()),
                MirType::OpaqueHandle(chan_oid),
                Span::DUMMY,
            ),
            (Some("buf".into()), MirType::String, Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    b5.register_handoff_site(
        b5.current_block(),
        HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 1,
                mode: HandoffMode::Transfer,
                aliases: vec![],
                relies_on_drain: true,
            }],
        },
    );
    let bb_ok5 = b5.new_block();
    b5.call(
        MirCallee::runtime(symbols::RT_CHANNEL_SEND),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok5,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b5.switch_to_block(bb_ok5);
    b5.ret(Span::DUMMY);
    assert_rejects(
        &m,
        &b5.finish(),
        VerifyErrorKind::MissingFlushSuspects { arg_index: 1 },
    );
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
