use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_mir::{
    AcquireSpec, BinaryOp, EnumVariantDef, ForLoopSpec, FuncId, LocalId, MirBuilder, MirCallee,
    MirModule, MirType, Operand, ParLetPropagateErr, ParLetSpec, Place, Rvalue, ScopedSpec,
    StatementKind, format_function, verify_function, verify_module,
};

#[test]
fn golden_snapshot_checked_and_wrapping_add() {
    let mut m = MirModule::new("arith");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "add_pair",
        vec![
            (Some("a".into()), MirType::i64(), Span::DUMMY),
            (Some("b".into()), MirType::i64(), Span::DUMMY),
        ],
        MirType::i64(),
        Span::DUMMY,
    );
    let tmp = b.new_temp(MirType::i64(), Some("checked".into()), Span::DUMMY);
    b.assign(
        tmp,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::copy_local(LocalId::new(1)),
            rhs: Operand::copy_local(LocalId::new(2)),
        },
        Span::DUMMY,
    );
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::BinaryOp {
            op: BinaryOp::WrapAdd,
            lhs: Operand::move_local(tmp),
            rhs: Operand::const_i64(1),
        },
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);
    let fid = m.add_function(b.finish());

    verify_module(&m).expect("valid arith function");
    let dump = format_function(&m, m.function(fid).unwrap());
    let expected = "\
fn add_pair(_1: Int /* a */, _2: Int /* b */) -> Int {
  var _0: Int; // return
  var _3: Int; // checked

  bb0: {
    _3 = Copy(_1) + Copy(_2);
    _0 = Move(_3) &+ const 1_i64;
    return;
  }
}
";
    assert_eq!(dump, expected);
}

#[test]
fn scoped_acquire_arms_before_poll_and_verifies() {
    let mut m = MirModule::new("scoped_test");
    let gate_id = m.add_opaque("Semaphore", false, true, false, false, false);
    let gate_ty = MirType::OpaqueHandle(gate_id);

    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "with_permit",
        vec![(Some("gate".into()), gate_ty, Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );

    let res = b.lower_scoped(
        ScopedSpec {
            acquire: Some(AcquireSpec {
                callee: MirCallee::runtime(symbols::RT_SEMAPHORE_ACQUIRE),
                args: vec![Operand::copy_local(LocalId::new(1))],
                resource_ty: MirType::Void,
                commits_grant: true,
            }),
            result_ty: MirType::i64(),
            child_scope_local: None,
            outer_err: None,
            outer_cancel: None,
            span: Span::DUMMY,
        },
        |b, _res_local, targets| {
            b.assign(
                targets.result_local,
                Rvalue::Use(Operand::const_i64(42)),
                Span::DUMMY,
            );
            b.goto(targets.ok_block, Span::DUMMY);
        },
        |b, _res_local| {
            let bb_after_release = b.new_block();
            b.call(
                MirCallee::runtime(symbols::RT_SEMAPHORE_RELEASE),
                vec![Operand::copy_local(LocalId::new(1))],
                None,
                bb_after_release,
                None,
                None,
                false,
                Span::DUMMY,
            );
            b.switch_to_block(bb_after_release);
        },
    );

    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::move_local(res.result_local)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let func = b.finish();
    verify_function(&m, &func).expect("canonical scoped lowering must verify cleanly");

    // Verify exact ordering in the handoff block: ArmExitAction BEFORE PollCheck!
    let handoff_block = func
        .blocks
        .iter()
        .find(|blk| {
            blk.statements
                .iter()
                .any(|s| matches!(s.kind, StatementKind::ArmExitAction(_)))
        })
        .expect("handoff block with ArmExitAction");
    let arm_pos = handoff_block
        .statements
        .iter()
        .position(|s| matches!(s.kind, StatementKind::ArmExitAction(_)))
        .unwrap();
    let poll_pos = handoff_block
        .statements
        .iter()
        .position(|s| matches!(s.kind, StatementKind::PollCheck))
        .unwrap();
    assert!(
        arm_pos < poll_pos,
        "ArmExitAction must precede PollCheck after commits_grant"
    );

    let dump = format_function(&m, &func);
    assert!(dump.contains("[commits_grant]"));
    assert!(dump.contains("ArmExitAction(exit#0)"));
    assert!(dump.contains("SetCancelMask(true)"));
    assert!(dump.contains("ConsumeExitAction(exit#0)"));
    assert!(dump.contains("SetCancelMask(false)"));
    assert!(dump.contains("runtime::rt_semaphore_release"));
}

#[test]
fn for_loop_lowering_has_traversal_scope_backedge_poll_and_verifies() {
    let mut m = MirModule::new("loop_test");
    let opt_int = m.add_enum(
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
    let cursor_opaque = m.add_opaque("IntCursor", false, false, false, false, false);

    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "sum_stream",
        vec![(Some("src".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );

    let total = b.new_local(MirType::i64(), true, Some("total".into()), Span::DUMMY);
    b.assign(total, Rvalue::Use(Operand::const_i64(0)), Span::DUMMY);

    let _loop_res = b.lower_for_loop(
        ForLoopSpec {
            source: Operand::copy_local(LocalId::new(1)),
            cursor_factory: MirCallee::runtime("rt_test_cursor"),
            next_callee: MirCallee::runtime("rt_test_next"),
            cursor_ty: MirType::OpaqueHandle(cursor_opaque),
            optional_item_ty: MirType::Enum(opt_int),
            some_tag: 1,
            item_ty: MirType::i64(),
            outer_err: None,
            outer_cancel: None,
            span: Span::DUMMY,
        },
        |b, item_local, targets| {
            // Break early if item == 0 (cursor position preserved!), else add to total.
            let cond = b.new_temp(MirType::Bool, Some("is_zero".into()), Span::DUMMY);
            b.assign(
                cond,
                Rvalue::BinaryOp {
                    op: BinaryOp::Eq,
                    lhs: Operand::copy_local(item_local),
                    rhs: Operand::const_i64(0),
                },
                Span::DUMMY,
            );
            let bb_add = b.new_block();
            b.switch_int(
                Operand::move_local(cond),
                vec![(1, targets.break_block)],
                bb_add,
                Span::DUMMY,
            );
            b.switch_to_block(bb_add);
            b.assign(
                total,
                Rvalue::BinaryOp {
                    op: BinaryOp::Add,
                    lhs: Operand::copy_local(total),
                    rhs: Operand::move_local(item_local),
                },
                Span::DUMMY,
            );
            b.goto(targets.continue_block, Span::DUMMY);
        },
    );

    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::move_local(total)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let func = b.finish();
    verify_function(&m, &func).expect("canonical for loop must verify cleanly");

    let dump = format_function(&m, &func);
    // A partially moved optional still executes its destructor. The item
    // must have a separate claim when it owns strings or other buffers.
    assert!(
        dump.lines()
            .any(|line| line.contains("Copy(") && line.contains(" as #1.0)")),
        "{dump}"
    );
    assert!(dump.contains("runtime::rt_scope_begin"));
    assert!(dump.contains("rt_poll_check"));
    assert!(dump.contains("runtime::rt_scope_cancel"));
    assert!(dump.contains("runtime::rt_scope_drain"));
    assert!(dump.contains("runtime::rt_scope_end"));
}

#[test]
fn for_loop_fallible_outer_err_drains_traversal_scope_and_verifies() {
    let mut m = MirModule::new("loop_err_test");
    let opt_int = m.add_enum(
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
    let cursor_opaque = m.add_opaque("IntCursor", false, false, false, false, false);

    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "sum_fallible_stream",
        vec![(Some("src".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );

    let total = b.new_local(MirType::i64(), true, Some("total".into()), Span::DUMMY);
    b.assign(total, Rvalue::Use(Operand::const_i64(0)), Span::DUMMY);

    let bb_outer_err = b.new_block();
    b.func_mut().blocks[bb_outer_err.index()].terminator = Some(finch_mir::Terminator::new(
        finch_mir::TerminatorKind::PropagateError { error: None },
        Span::DUMMY,
    ));

    let _loop_res = b.lower_for_loop(
        ForLoopSpec {
            source: Operand::copy_local(LocalId::new(1)),
            cursor_factory: MirCallee::runtime("rt_test_cursor"),
            next_callee: MirCallee::runtime("rt_test_next"),
            cursor_ty: MirType::OpaqueHandle(cursor_opaque),
            optional_item_ty: MirType::Enum(opt_int),
            some_tag: 1,
            item_ty: MirType::i64(),
            outer_err: Some(bb_outer_err),
            outer_cancel: None,
            span: Span::DUMMY,
        },
        |b, item_local, targets| {
            // Propagate `?` from inside loop body via `targets.err_block` (must drain traversal scope!).
            let cond = b.new_temp(MirType::Bool, Some("is_bad".into()), Span::DUMMY);
            b.assign(
                cond,
                Rvalue::BinaryOp {
                    op: BinaryOp::Lt,
                    lhs: Operand::copy_local(item_local),
                    rhs: Operand::const_i64(0),
                },
                Span::DUMMY,
            );
            let bb_ok_body = b.new_block();
            b.switch_int(
                Operand::move_local(cond),
                vec![(1, targets.err_block)],
                bb_ok_body,
                Span::DUMMY,
            );
            b.switch_to_block(bb_ok_body);
            b.assign(
                total,
                Rvalue::BinaryOp {
                    op: BinaryOp::Add,
                    lhs: Operand::copy_local(total),
                    rhs: Operand::move_local(item_local),
                },
                Span::DUMMY,
            );
            b.goto(targets.continue_block, Span::DUMMY);
        },
    );

    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::move_local(total)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let func = b.finish();
    verify_function(&m, &func)
        .expect("fallible for loop with outer_err must drain traversal scope on all error edges");
}

#[test]
fn par_let_propagating_and_plain_lower_distinct_child_thunks_and_verify() {
    let mut m = MirModule::new("par_test");
    let res_int = m.add_enum(
        "Result<Int, Int>",
        vec![
            EnumVariantDef::new(0, "ok", vec![MirType::i64()]),
            EnumVariantDef::new(1, "err", vec![MirType::i64()]),
        ],
        true,
        false,
        false,
        Span::DUMMY,
    );

    // Reserve func#0 for parent, thunks will be added to module as func#1, func#2.
    let parent_stub = finch_mir::MirFunction::new(
        FuncId::new(0),
        "checkout",
        vec![(Some("id".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    let parent_id = m.add_function(parent_stub);

    let mut b = MirBuilder::new_function(
        parent_id,
        "checkout",
        vec![(Some("id".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );

    let scope = b.new_temp(MirType::RawPtr, Some("par_scope".into()), Span::DUMMY);
    let bb_after_begin = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_SCOPE_BEGIN),
        vec![],
        Some(Place::local(scope)),
        bb_after_begin,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb_after_begin);

    // Admission can block before a child exists. Even then, the scope
    // must drain any earlier children before the parent unwinds.
    let outer_cancel = b.new_block();
    // 1. `par let a = fetch(id)?` — child thunk signals `rt_scope_signal_err` on `.err`!
    let slot_a = b.lower_par_let(
        &mut m,
        ParLetSpec {
            binding_name: "a".into(),
            scope_local: scope,
            callee: MirCallee::runtime("rt_test_fetch"),
            args: vec![Operand::copy_local(LocalId::new(1))],
            arg_tys: vec![MirType::i64()],
            handoff_args: vec![],
            resolved_ty: MirType::i64(),
            propagate_err: Some(ParLetPropagateErr {
                result_enum_ty: MirType::Enum(res_int),
                err_ty: MirType::i64(),
                ok_tag: 0,
                err_tag: 1,
            }),
            parent_waits: false,
            outer_cancel,
            span: Span::DUMMY,
        },
    );

    // 2. `par let raw = fetch(id)` — plain, no `rt_scope_signal_err`!
    let slot_raw = b.lower_par_let(
        &mut m,
        ParLetSpec {
            binding_name: "raw".into(),
            scope_local: scope,
            callee: MirCallee::runtime("rt_test_fetch"),
            args: vec![Operand::copy_local(LocalId::new(1))],
            arg_tys: vec![MirType::i64()],
            handoff_args: vec![],
            resolved_ty: MirType::Enum(res_int),
            propagate_err: None,
            parent_waits: false,
            outer_cancel,
            span: Span::DUMMY,
        },
    );

    // Lazy first-read of `a` (joins if pending, caches for reuse)
    let a_val = b.emit_par_let_read(&slot_a, None, Some(outer_cancel), Span::DUMMY);
    // Drain scope before returning
    let _ = b.emit_scope_exit_drain(scope, Span::DUMMY);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(a_val)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    b.switch_to_block(outer_cancel);
    b.emit_scope_exit_drain(scope, Span::DUMMY);
    b.propagate_cancel(Span::DUMMY);
    *m.function_mut(parent_id).unwrap() = b.finish();

    verify_module(&m).expect("parent + both par let thunks must verify cleanly");

    // Thunk for `par let a = fetch(id)?` MUST contain `rt_scope_signal_err`!
    let thunk_a_dump = format_function(&m, m.function(slot_a.thunk_id).unwrap());
    assert!(
        thunk_a_dump.contains("runtime::rt_scope_signal_err"),
        "propagating par let thunk must call rt_scope_signal_err:\n{thunk_a_dump}"
    );

    // Thunk for plain `par let raw = fetch(id)` MUST NOT contain `rt_scope_signal_err`!
    let thunk_raw_dump = format_function(&m, m.function(slot_raw.thunk_id).unwrap());
    assert!(
        !thunk_raw_dump.contains("runtime::rt_scope_signal_err"),
        "plain par let thunk must NOT call rt_scope_signal_err:\n{thunk_raw_dump}"
    );

    // Parent must contain lazy `rt_task_join` + `rt_scope_cancel` + masked `rt_scope_drain`.
    let parent_dump = format_function(&m, m.function(parent_id).unwrap());
    assert!(parent_dump.contains("runtime::rt_scope_spawn"));
    assert!(parent_dump.contains("runtime::rt_task_join"));
    assert!(parent_dump.contains("runtime::rt_scope_cancel"));
    assert!(parent_dump.contains("runtime::rt_scope_drain"));
}

#[test]
fn scoped_without_acquire_drains_child_scope_before_masked_on_exit() {
    let m = MirModule::new("scoped_child_drain");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "scoped_with_children",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );

    let child_scope = b.new_temp(MirType::RawPtr, Some("child_scope".into()), Span::DUMMY);
    let bb_enter_scoped = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_SCOPE_BEGIN),
        vec![],
        Some(Place::local(child_scope)),
        bb_enter_scoped,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb_enter_scoped);

    let _ = b.lower_scoped(
        ScopedSpec {
            acquire: None,
            result_ty: MirType::Void,
            child_scope_local: Some(child_scope),
            outer_err: None,
            outer_cancel: None,
            span: Span::DUMMY,
        },
        |b, res, targets| {
            assert!(res.is_none());
            b.goto(targets.ok_block, Span::DUMMY);
        },
        |b, _res| {
            let bb_done = b.new_block();
            b.call(
                MirCallee::runtime(symbols::RT_PRINT_I64),
                vec![Operand::const_i64(1)],
                None,
                bb_done,
                None,
                None,
                false,
                Span::DUMMY,
            );
            b.switch_to_block(bb_done);
        },
    );
    b.ret(Span::DUMMY);

    let func = b.finish();
    verify_function(&m, &func)
        .expect("scoped without acquire and with child scope drain must verify");

    let dump = format_function(&m, &func);
    // Child drain MUST happen before ConsumeExitAction!
    let pos_drain = dump.find("runtime::rt_scope_drain").unwrap();
    let pos_consume = dump.find("ConsumeExitAction(exit#0)").unwrap();
    assert!(
        pos_drain < pos_consume,
        "child scope drain must precede ConsumeExitAction:\n{dump}"
    );
}

#[test]
fn golden_snapshot_format_module_is_deterministic() {
    let mut m = MirModule::new("demo");
    let pt = m.add_struct(
        "Point",
        vec![
            finch_mir::FieldDef::immutable("x", MirType::i64()),
            finch_mir::FieldDef::immutable("y", MirType::i64()),
        ],
        true,
        false,
        false,
        Span::DUMMY,
    );
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "origin_x",
        vec![(Some("p".into()), MirType::Struct(pt), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::Copy(Place::local(LocalId::new(1)).field(0))),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);
    m.add_function(b.finish());

    let snap = finch_mir::format_module(&m);
    let expected = "\
module demo {
  struct Point { let x: Int, let y: Int } // send=true reaches_cycle=false

  fn origin_x(_1: Point /* p */) -> Int {
    var _0: Int; // return

    bb0: {
      _0 = Copy(_1.0);
      return;
    }
  }
}
";
    assert_eq!(snap, expected);
}
