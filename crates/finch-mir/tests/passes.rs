use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_mir::{
    AggregateKind, BinaryOp, ClassKind, EnumShape, EnumVariantDef, FieldDef, FuncId, HandoffArg,
    HandoffMeta, HandoffMode, LocalId, MirBuilder, MirCallee, MirConst, MirModule, MirType,
    Operand, Place, Rvalue, format_function, run_arc_elaboration, run_cursor_sroa,
    run_handoff_lowering, run_module_pipeline, verify_function, verify_module,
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

// ---------------------------------------------------------------------------
// Pass 1: Cursor SROA (`Range` and `Array` cursors + escaping negative check)
// ---------------------------------------------------------------------------

#[test]
fn cursor_sroa_scalarizes_array_cursor_loop_preserving_poll_and_snapshot_arc() {
    let mut m = MirModule::new("sroa_array");
    let arr_int = MirType::array(MirType::i64());
    let array_cursor_cid = m.add_class(
        "ArrayCursor<Int>",
        vec![
            FieldDef::immutable("snapshot", arr_int.clone()),
            FieldDef::mutable("index", MirType::i64()),
            FieldDef::immutable("len", MirType::i64()),
        ],
        false,
        false,
        false,
        false,
        ClassKind::ArrayCursor {
            elem_ty: MirType::i64(),
        },
        Span::DUMMY,
    );

    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "sum_array",
        vec![(Some("input".into()), arr_int.clone(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );

    // Unused traversal scope that should be elided because ArrayCursor ignores it.
    let loop_scope = b.new_temp(MirType::RawPtr, Some("loop_scope".into()), Span::DUMMY);
    let bb_init = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_SCOPE_BEGIN),
        vec![Operand::NULL],
        Some(Place::local(loop_scope)),
        bb_init,
        None,
        None,
        false,
        Span::DUMMY,
    );

    b.switch_to_block(bb_init);
    let arr_len = b.new_temp(MirType::i64(), Some("arr_len".into()), Span::DUMMY);
    let bb_alloc = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_ARRAY_LEN),
        vec![Operand::copy_local(LocalId::new(1))],
        Some(Place::local(arr_len)),
        bb_alloc,
        None,
        None,
        false,
        Span::DUMMY,
    );

    b.switch_to_block(bb_alloc);
    let cursor = b.new_local(
        MirType::Class(array_cursor_cid),
        false,
        Some("cur".into()),
        Span::DUMMY,
    );
    b.assign(
        cursor,
        Rvalue::AllocClass {
            class_id: array_cursor_cid,
            fields: vec![
                Operand::copy_local(LocalId::new(1)),
                Operand::const_i64(0),
                Operand::move_local(arr_len),
            ],
        },
        Span::DUMMY,
    );

    let total = b.new_local(MirType::i64(), true, Some("total".into()), Span::DUMMY);
    b.assign(total, Rvalue::Use(Operand::const_i64(0)), Span::DUMMY);

    let bb_header = b.new_block();
    let bb_body = b.new_block();
    let bb_done = b.new_block();
    b.goto(bb_header, Span::DUMMY);

    // Header: if cursor->index < cursor->len goto bb_body else bb_done
    b.switch_to_block(bb_header);
    let has_next = b.new_temp(MirType::Bool, Some("has_next".into()), Span::DUMMY);
    b.assign(
        has_next,
        Rvalue::BinaryOp {
            op: BinaryOp::Lt,
            lhs: Operand::Copy(Place::local(cursor).class_field(1)),
            rhs: Operand::Copy(Place::local(cursor).class_field(2)),
        },
        Span::DUMMY,
    );
    b.switch_int(
        Operand::move_local(has_next),
        vec![(1, bb_body)],
        bb_done,
        Span::DUMMY,
    );

    // Body: item = cursor->snapshot[cursor->index]; index += 1; total += item; PollCheck; goto header
    b.switch_to_block(bb_body);
    let idx_val = b.new_temp(MirType::i64(), Some("idx".into()), Span::DUMMY);
    b.assign(
        idx_val,
        Rvalue::Use(Operand::Copy(Place::local(cursor).class_field(1))),
        Span::DUMMY,
    );
    let item = b.new_temp(MirType::i64(), Some("item".into()), Span::DUMMY);
    b.assign(
        item,
        Rvalue::Use(Operand::Copy(
            Place::local(cursor).class_field(0).index(idx_val),
        )),
        Span::DUMMY,
    );
    b.assign(
        Place::local(cursor).class_field(1),
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::move_local(idx_val),
            rhs: Operand::const_i64(1),
        },
        Span::DUMMY,
    );
    b.assign(
        total,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::copy_local(total),
            rhs: Operand::move_local(item),
        },
        Span::DUMMY,
    );
    b.poll_check(Span::DUMMY);
    b.goto(bb_header, Span::DUMMY);

    // Done: drain unused scope, return total
    b.switch_to_block(bb_done);
    let _ = b.emit_scope_exit_drain(loop_scope, Span::DUMMY);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::move_local(total)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let id = m.add_function(b.finish());
    let stats = run_module_pipeline(&mut m).expect("SROA + ARC pipeline must verify");
    let func = &m.functions[id.index()];
    assert_eq!(stats.cursor_sroa.cursors_replaced, 1);
    assert_eq!(stats.cursor_sroa.scopes_elided, 1);

    let dump = format_function(&m, func);
    // Zero heap cursor allocation, zero traversal scope calls, PollCheck preserved!
    assert!(
        !dump.contains("AllocClass ArrayCursor"),
        "ArrayCursor heap allocation must be eliminated:\n{dump}"
    );
    assert!(
        !dump.contains("rt_scope_begin") && !dump.contains("rt_scope_drain"),
        "unused traversal scope must be elided:\n{dump}"
    );
    assert!(
        dump.contains("PollCheck;"),
        "back-edge PollCheck must be preserved:\n{dump}"
    );
    // Snapshot ARC ownership preserved (`RcDec` on exit)!
    assert!(
        dump.contains("RcDec("),
        "Array snapshot must still be released on exit:\n{dump}"
    );
}

#[test]
fn cursor_sroa_scalarizes_range_cursor_and_rejects_escaping_cursor() {
    let mut m = MirModule::new("sroa_range");
    let range_cid = m.add_class(
        "RangeCursor",
        vec![
            FieldDef::mutable("index", MirType::i64()),
            FieldDef::immutable("bound", MirType::i64()),
        ],
        false,
        false,
        false,
        false,
        ClassKind::RangeCursor { inclusive: false },
        Span::DUMMY,
    );

    // Reuse one RangeCursor allocation for a call and a local loop.
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "sum_range",
        vec![(Some("n".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    let cur = b.new_local(
        MirType::Class(range_cid),
        false,
        Some("r".into()),
        Span::DUMMY,
    );
    b.assign(
        cur,
        Rvalue::AllocClass {
            class_id: range_cid,
            fields: vec![Operand::const_i64(0), Operand::copy_local(LocalId::new(1))],
        },
        Span::DUMMY,
    );
    // An external call can keep its second argument. Reading one field
    // for the first argument must leave the cursor intact.
    let mut call = MirBuilder::new(b.func().clone());
    let alias = call.new_temp(MirType::Class(range_cid), None, Span::DUMMY);
    call.assign(alias, Rvalue::Use(Operand::move_local(cur)), Span::DUMMY);
    let done = call.new_block();
    call.call(
        MirCallee::Direct(FuncId::new(99)),
        vec![
            Operand::Copy(Place::local(alias).class_field(0)),
            Operand::move_local(alias),
        ],
        Some(Place::local(LocalId::RETURN_PLACE)),
        done,
        None,
        None,
        false,
        Span::DUMMY,
    );
    call.switch_to_block(done);
    call.ret(Span::DUMMY);
    let mut through_call = call.finish();
    verify_function(&m, &through_call).expect("valid cursor arguments");
    assert_eq!(
        run_cursor_sroa(&m, &mut through_call).cursors_replaced,
        0,
        "passing a field first must not hide a later cursor alias"
    );
    verify_function(&m, &through_call).expect("forwarded cursor remains live");

    // The local loop only needs the individual fields.
    let acc = b.new_local(MirType::i64(), true, Some("acc".into()), Span::DUMMY);
    b.assign(acc, Rvalue::Use(Operand::const_i64(0)), Span::DUMMY);

    let bb_hdr = b.new_block();
    let bb_body = b.new_block();
    let bb_exit = b.new_block();
    b.goto(bb_hdr, Span::DUMMY);

    b.switch_to_block(bb_hdr);
    let cmp = b.new_temp(MirType::Bool, None, Span::DUMMY);
    b.assign(
        cmp,
        Rvalue::BinaryOp {
            op: BinaryOp::Lt,
            lhs: Operand::Copy(Place::local(cur).class_field(0)),
            rhs: Operand::Copy(Place::local(cur).class_field(1)),
        },
        Span::DUMMY,
    );
    b.switch_int(
        Operand::move_local(cmp),
        vec![(1, bb_body)],
        bb_exit,
        Span::DUMMY,
    );

    b.switch_to_block(bb_body);
    b.assign(
        acc,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::copy_local(acc),
            rhs: Operand::Copy(Place::local(cur).class_field(0)),
        },
        Span::DUMMY,
    );
    b.assign(
        Place::local(cur).class_field(0),
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::Copy(Place::local(cur).class_field(0)),
            rhs: Operand::const_i64(1),
        },
        Span::DUMMY,
    );
    b.poll_check(Span::DUMMY);
    b.goto(bb_hdr, Span::DUMMY);

    b.switch_to_block(bb_exit);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::move_local(acc)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let id = m.add_function(b.finish());
    let s = run_module_pipeline(&mut m).expect("scalarized range loop verifies");
    assert_eq!(s.cursor_sroa.cursors_replaced, 1);
    let dump = format_function(&m, &m.functions[id.index()]);
    assert!(!dump.contains("AllocClass"));
    assert!(dump.contains("PollCheck;"));

    // A returned cursor must also keep its identity.
    let mut b_esc = MirBuilder::new_function(
        FuncId::new(1),
        "make_range_cursor",
        vec![(Some("n".into()), MirType::i64(), Span::DUMMY)],
        MirType::Class(range_cid),
        Span::DUMMY,
    );
    let esc_cur = b_esc.new_local(
        MirType::Class(range_cid),
        false,
        Some("cur".into()),
        Span::DUMMY,
    );
    b_esc.assign(
        esc_cur,
        Rvalue::AllocClass {
            class_id: range_cid,
            fields: vec![Operand::const_i64(0), Operand::copy_local(LocalId::new(1))],
        },
        Span::DUMMY,
    );
    b_esc.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::move_local(esc_cur)),
        Span::DUMMY,
    );
    b_esc.ret(Span::DUMMY);

    let mut esc_fn = b_esc.finish();
    let s_esc = run_cursor_sroa(&m, &mut esc_fn);
    assert_eq!(s_esc.cursors_replaced, 0);
    assert!(format_function(&m, &esc_fn).contains("AllocClass RangeCursor"));
    verify_function(&m, &esc_fn).expect("escaping cursor remains valid");
}

#[test]
fn cursor_sroa_skips_already_elaborated_multi_alias_array_cursor_without_leaking_snapshot() {
    let mut m = MirModule::new("sroa_multi_alias_elaborated");
    let arr_int = MirType::array(MirType::i64());
    let array_cursor_cid = m.add_class(
        "ArrayCursor<Int>",
        vec![
            FieldDef::immutable("snapshot", arr_int.clone()),
            FieldDef::mutable("index", MirType::i64()),
            FieldDef::immutable("len", MirType::i64()),
        ],
        false,
        false,
        false,
        false,
        ClassKind::ArrayCursor {
            elem_ty: MirType::i64(),
        },
        Span::DUMMY,
    );

    // Already-elaborated MIR with two cursor aliases (`c2 = Move(c1)` + explicit `RcDec(c2)`).
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "elaborated_multi_alias_cursor",
        vec![(Some("arr".into()), arr_int, Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    let c1 = b.new_local(
        MirType::Class(array_cursor_cid),
        false,
        Some("c1".into()),
        Span::DUMMY,
    );
    let c2 = b.new_local(
        MirType::Class(array_cursor_cid),
        false,
        Some("c2".into()),
        Span::DUMMY,
    );
    b.assign(
        c1,
        Rvalue::AllocClass {
            class_id: array_cursor_cid,
            fields: vec![
                Operand::move_local(LocalId::new(1)),
                Operand::const_i64(0),
                Operand::const_i64(4),
            ],
        },
        Span::DUMMY,
    );
    b.assign(c2, Rvalue::Use(Operand::move_local(c1)), Span::DUMMY);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::Copy(Place::local(c2).class_field(2))),
        Span::DUMMY,
    );
    b.rc_dec(c2, false, Span::DUMMY);
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    verify_function(&m, &func).expect("pre-SROA elaborated MIR is valid");
    let stats = run_cursor_sroa(&m, &mut func);
    assert_eq!(
        stats.cursors_replaced, 0,
        "already-elaborated multi-alias cursor must not be scalarized and leak snapshot"
    );
    verify_function(&m, &func).expect("post-SROA MIR must still verify with zero leaks");
}

// ---------------------------------------------------------------------------
// Pass 2: ARC Elaboration (last-use Move, DropFlags, Strict Replacement Order)
// ---------------------------------------------------------------------------

#[test]
fn arc_elaborate_last_use_move_vs_retained_copy() {
    let mut m = MirModule::new("arc_decorate");
    let mut b_helper = MirBuilder::new_function(
        FuncId::new(99),
        "concat_owned",
        vec![
            (Some("a".into()), MirType::String, Span::DUMMY),
            (Some("b".into()), MirType::String, Span::DUMMY),
        ],
        MirType::String,
        Span::DUMMY,
    );
    b_helper.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::move_local(LocalId::new(1))),
        Span::DUMMY,
    );
    b_helper.ret(Span::DUMMY);
    m.functions.push(b_helper.finish());

    // Case A: Consuming `Direct` call; `name` has NO further uses -> Copy(_1) promoted to Move(_1), zero RcInc/RcDec!
    let mut b_last = MirBuilder::new_function(
        FuncId::new(0),
        "decorate_last_use",
        vec![(Some("name".into()), MirType::String, Span::DUMMY)],
        MirType::String,
        Span::DUMMY,
    );
    let prefix = b_last.new_temp(MirType::String, Some("prefix".into()), Span::DUMMY);
    b_last.assign(
        prefix,
        Rvalue::Use(Operand::const_str("Hello, ")),
        Span::DUMMY,
    );
    let bb_ok = b_last.new_block();
    let bb_err = b_last.new_block();
    let bb_cancel = b_last.new_block();
    b_last.call(
        MirCallee::Direct(FuncId::new(99)),
        vec![
            Operand::move_local(prefix),
            Operand::copy_local(LocalId::new(1)),
        ],
        Some(Place::local(LocalId::RETURN_PLACE)),
        bb_ok,
        Some(bb_err),
        Some(bb_cancel),
        false,
        Span::DUMMY,
    );
    b_last.switch_to_block(bb_ok);
    b_last.ret(Span::DUMMY);
    b_last.switch_to_block(bb_err);
    b_last.propagate_error(None, Span::DUMMY);
    b_last.switch_to_block(bb_cancel);
    b_last.propagate_cancel(Span::DUMMY);

    let mut fn_last = b_last.finish();
    let stats_last = run_arc_elaboration(&m, &mut fn_last);
    verify_function(&m, &fn_last).expect("last-use promoted decorate must verify");
    assert_eq!(stats_last.copies_promoted_to_moves, 1);
    assert_eq!(stats_last.rc_incs_inserted, 0);
    assert_eq!(stats_last.rc_decs_inserted, 0);

    // Case B: Consuming `Direct` call; `name` IS read again on `ok` -> RcInc inserted, RcDec emitted on err/cancel!
    let mut b_live = MirBuilder::new_function(
        FuncId::new(1),
        "decorate_and_log",
        vec![(Some("name".into()), MirType::String, Span::DUMMY)],
        MirType::String,
        Span::DUMMY,
    );
    let prefix2 = b_live.new_temp(MirType::String, Some("prefix".into()), Span::DUMMY);
    b_live.assign(
        prefix2,
        Rvalue::Use(Operand::const_str("Hello, ")),
        Span::DUMMY,
    );
    let bb_ok2 = b_live.new_block();
    let bb_logged = b_live.new_block();
    let bb_err2 = b_live.new_block();
    let bb_cancel2 = b_live.new_block();
    b_live.call(
        MirCallee::Direct(FuncId::new(99)),
        vec![
            Operand::move_local(prefix2),
            Operand::copy_local(LocalId::new(1)),
        ],
        Some(Place::local(LocalId::RETURN_PLACE)),
        bb_ok2,
        Some(bb_err2),
        Some(bb_cancel2),
        false,
        Span::DUMMY,
    );
    b_live.switch_to_block(bb_ok2);
    b_live.call(
        MirCallee::runtime(symbols::RT_PRINT_STR),
        vec![Operand::copy_local(LocalId::new(1))],
        None,
        bb_logged,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_live.switch_to_block(bb_logged);
    b_live.ret(Span::DUMMY);
    b_live.switch_to_block(bb_err2);
    b_live.propagate_error(None, Span::DUMMY);
    b_live.switch_to_block(bb_cancel2);
    b_live.propagate_cancel(Span::DUMMY);

    let mut fn_live = b_live.finish();
    let stats_live = run_arc_elaboration(&m, &mut fn_live);
    verify_function(&m, &fn_live).expect("retained-copy decorate must verify");
    assert_eq!(stats_live.rc_incs_inserted, 1);
    assert!(stats_live.rc_decs_inserted >= 2);
    let dump = format_function(&m, &fn_live);
    assert!(dump.contains("RcInc(_1);"));
    assert!(dump.contains("RcDec(_1, cyclic=false);"));
}

#[test]
fn a_borrowed_element_is_released_on_every_call_exit() {
    use finch_mir::{StatementKind, TerminatorKind};

    let module = MirModule::new("borrowed_elements");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "replace",
        vec![
            (
                Some("all".into()),
                MirType::Array(Box::new(MirType::String)),
                Span::DUMMY,
            ),
            (Some("at".into()), MirType::i64(), Span::DUMMY),
        ],
        MirType::String,
        Span::DUMMY,
    );
    let ok = b.new_block();
    let err = b.new_block();
    let cancel = b.new_block();
    let element = Place {
        local: LocalId::new(1),
        projections: vec![finch_mir::Projection::Index(LocalId::new(2))],
    };
    b.call(
        MirCallee::runtime(symbols::RT_STRING_SPLIT),
        vec![Operand::Copy(element.clone()), Operand::const_str("a")],
        Some(Place::local(LocalId::RETURN_PLACE)),
        ok,
        Some(err),
        Some(cancel),
        false,
        Span::DUMMY,
    );
    b.switch_to_block(ok);
    b.ret(Span::DUMMY);
    b.switch_to_block(err);
    b.propagate_error(None, Span::DUMMY);
    b.switch_to_block(cancel);
    b.propagate_cancel(Span::DUMMY);

    let mut f = b.finish();
    f.is_cancellable = true;
    run_arc_elaboration(&module, &mut f);
    verify_function(&module, &f).expect("valid three-way borrow");
    let entry = &f.blocks[0];
    let TerminatorKind::Call {
        args,
        ok,
        err: Some(err),
        cancel: Some(cancel),
        ..
    } = &entry.terminator.as_ref().expect("call").kind
    else {
        panic!("lost call exits");
    };
    let Operand::Copy(owner) = &args[0] else {
        panic!("an element needs an owner");
    };
    assert_eq!(args[1], Operand::const_str("a"), "a literal needs none");
    assert!(entry.statements.iter().any(|s| matches!(&s.kind,
        StatementKind::Assign {dest, value: Rvalue::Use(op)} if dest == owner && *op == Operand::Copy(element.clone())
    )));
    for edge in [ok, err, cancel] {
        let cleanup = &f.blocks[edge.index()];
        let releases = cleanup
            .statements
            .iter()
            .filter(|s| {
                matches!(
                    &s.kind, StatementKind::RcDec { place, .. } if place == owner
                )
            })
            .count();
        assert_eq!(releases, 1, "missing or double release on {edge:?}");
    }
}

#[test]
fn arc_elaborate_runtime_borrows_and_overwritten_call_dest() {
    let m = MirModule::new("arc_rt_borrow");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "borrow_and_overwrite",
        vec![(Some("name".into()), MirType::String, Span::DUMMY)],
        MirType::String,
        Span::DUMMY,
    );
    let prefix = b.new_temp(MirType::String, Some("prefix".into()), Span::DUMMY);
    b.assign(
        prefix,
        Rvalue::Use(Operand::const_str("Hello, ")),
        Span::DUMMY,
    );
    let acc = b.new_local(MirType::String, true, Some("acc".into()), Span::DUMMY);
    let bb1 = b.new_block();
    let bb2 = b.new_block();
    // First call: `RT_STRING_CONCAT` consumes `prefix` (`Move`) and borrows `name` (`Copy`).
    b.call(
        MirCallee::runtime(symbols::RT_STRING_CONCAT),
        vec![
            Operand::move_local(prefix),
            Operand::copy_local(LocalId::new(1)),
        ],
        Some(Place::local(acc)),
        bb1,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb1);
    // Second call: consumes a claim on `acc` while `acc` keeps its own until the
    // result replaces it.
    b.call(
        MirCallee::runtime(symbols::RT_STRING_CONCAT),
        vec![
            Operand::copy_local(acc),
            Operand::copy_local(LocalId::new(1)),
        ],
        Some(Place::local(acc)),
        bb2,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb2);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::move_local(acc)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let mut f = b.finish();
    let stats = run_arc_elaboration(&m, &mut f);
    verify_function(&m, &f).expect("borrowed runtime call + overwritten dest must verify");
    assert_eq!(stats.copies_promoted_to_moves, 0);
    assert_eq!(stats.rc_incs_inserted, 1); // the consumed claim on acc
    assert_eq!(stats.replacements_ordered, 1);
    assert_eq!(stats.rc_decs_inserted, 2); // displaced acc + name
}

#[test]
fn assignment_and_call_commit_to_a_conditionally_initialized_slot() {
    for from_call in [false, true] {
        let module = MirModule::new("conditional_replacement");
        let span = Span::DUMMY;
        let mut b = MirBuilder::new_function(
            FuncId::new(0),
            "replace",
            vec![(Some("has_old".into()), MirType::Bool, span)],
            MirType::String,
            span,
        );
        let slot = b.new_local(MirType::String, true, Some("text".into()), span);
        let present = b.new_block();
        let write = b.new_block();
        b.switch_int(
            Operand::copy_local(LocalId::new(1)),
            vec![(1, present)],
            write,
            span,
        );
        b.switch_to_block(present);
        b.assign(slot, Rvalue::Use(Operand::const_str("old")), span);
        b.goto(write, span);
        b.switch_to_block(write);
        if from_call {
            let ok = b.new_block();
            let err = b.new_block();
            let cancel = b.new_block();
            b.call(
                MirCallee::runtime(symbols::RT_STRING_CONCAT),
                vec![Operand::const_str("n"), Operand::const_str("ew")],
                Some(Place::local(slot)),
                ok,
                Some(err),
                Some(cancel),
                false,
                span,
            );
            // A failed call must leave any old value available to cleanup.
            b.switch_to_block(err);
            b.propagate_error(None, span);
            b.switch_to_block(cancel);
            b.propagate_cancel(span);
            b.switch_to_block(ok);
        } else {
            b.assign(slot, Rvalue::Use(Operand::const_str("new")), span);
        }
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::move_local(slot)),
            span,
        );
        b.ret(span);
        let mut f = b.finish();
        let stats = run_arc_elaboration(&module, &mut f);
        assert_eq!(stats.drop_flags_materialized, 1);
        assert_eq!(stats.replacements_ordered, 1);
        verify_function(&module, &f).expect("all replacement and cancellation edges must balance");
    }
}

#[test]
fn arc_elaborate_materializes_drop_flag_on_conditional_init_and_verifies() {
    let m = MirModule::new("drop_flag_test");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "maybe_alloc",
        vec![(Some("cond".into()), MirType::Bool, Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    let msg = b.new_local(MirType::String, false, Some("msg".into()), Span::DUMMY);
    let bb_then = b.new_block();
    let bb_join = b.new_block();
    b.switch_int(
        Operand::copy_local(LocalId::new(1)),
        vec![(1, bb_then)],
        bb_join,
        Span::DUMMY,
    );
    b.switch_to_block(bb_then);
    b.assign(msg, Rvalue::Use(Operand::const_str("hello")), Span::DUMMY);
    b.goto(bb_join, Span::DUMMY);
    b.switch_to_block(bb_join);
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let stats = run_arc_elaboration(&m, &mut func);
    assert_eq!(stats.drop_flags_materialized, 1);
    verify_function(&m, &func).expect("drop-flag guarded conditional cleanup must verify cleanly");

    let dump = format_function(&m, &func);
    assert!(dump.contains("// drop_flag(_2)"));
    assert!(dump.contains("RcDec(_2, cyclic=false);"));
}

#[test]
fn arc_elaborate_enforces_strict_replacement_ordering_for_screen_token_example() {
    let mut m = MirModule::new("replacement_order");
    let token_cid = m.add_class(
        "Token",
        vec![FieldDef::immutable("id", MirType::i64())],
        true,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );
    let opt_token_eid = m.add_enum(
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
    m.set_enum_shape(opt_token_eid, EnumShape::Optional);
    let state_sid = m.add_struct(
        "ScreenState",
        vec![
            FieldDef::immutable("version", MirType::i64()),
            FieldDef::immutable("token", MirType::Enum(opt_token_eid)),
        ],
        false,
        false,
        false,
        Span::DUMMY,
    );
    let screen_cid = m.add_class(
        "Screen",
        vec![
            FieldDef::mutable("state", MirType::Struct(state_sid)),
            FieldDef::mutable("observed", MirType::i64()),
        ],
        false,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "replace_screen_state",
        vec![(
            Some("screen".into()),
            MirType::Class(screen_cid),
            Span::DUMMY,
        )],
        MirType::Void,
        Span::DUMMY,
    );

    // screen->state = ScreenState { version: 2, token: Optional<Token>.none }
    let none_tok = b.new_temp(
        MirType::Enum(opt_token_eid),
        Some("none".into()),
        Span::DUMMY,
    );
    b.assign(
        none_tok,
        Rvalue::Aggregate {
            kind: AggregateKind::Enum {
                enum_id: opt_token_eid,
                tag: 0,
            },
            operands: vec![],
        },
        Span::DUMMY,
    );
    b.assign(
        Place::local(LocalId::new(1)).class_field(0),
        Rvalue::Aggregate {
            kind: AggregateKind::Struct(state_sid),
            operands: vec![Operand::const_i64(2), Operand::move_local(none_tok)],
        },
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let stats = run_arc_elaboration(&m, &mut func);
    assert_eq!(stats.replacements_ordered, 1);
    verify_function(&m, &func).expect("strict replacement ordering must pass formal verifier");

    // Verify exact statement sequence in bb0:
    // 1. _replace_new = ScreenState { 2, Move(_none) }
    // 2. _replace_old = Copy(_1->0)
    // 3. _1->0 = Move(_replace_new)
    // 4. RcDec(_replace_old, cyclic=false)
    let dump = format_function(&m, &func);
    let pos_new = dump.find("= ScreenState {").unwrap();
    let pos_stash = dump.find("= Copy(_1->0);").unwrap();
    let pos_write = dump.find("_1->0 = Move(").unwrap();
    let pos_dec = dump.find("RcDec(_4, cyclic=false);").unwrap();
    assert!(pos_new < pos_stash && pos_stash < pos_write && pos_write < pos_dec);
}

#[test]
fn arc_elaborate_self_assignment_retains_new_before_releasing_old() {
    let m = MirModule::new("self_assign");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "self_assign_string",
        vec![],
        MirType::String,
        Span::DUMMY,
    );
    let s = b.new_local(MirType::String, true, Some("s".into()), Span::DUMMY);
    b.assign(s, Rvalue::Use(Operand::const_str("finch")), Span::DUMMY);
    // Self-assignment `s = Copy(s)` must retain before replacing and releasing old!
    b.assign(s, Rvalue::Use(Operand::copy_local(s)), Span::DUMMY);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(s)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let stats = run_arc_elaboration(&m, &mut func);
    assert_eq!(stats.replacements_ordered, 1);
    assert_eq!(stats.rc_incs_inserted, 1);
    verify_function(&m, &func).expect("self-assignment replacement order must verify cleanly");

    let dump = format_function(&m, &func);
    let pos_inc = dump.find("RcInc(_1);").expect("retain before copy");
    let pos_old = dump.find("= Move(_1);").expect("stash displaced old");
    let pos_write = dump.find("_1 = Move(_2);").expect("install new");
    let pos_dec = dump.find("RcDec(_3, cyclic=false);").expect("release old");
    assert!(pos_inc < pos_old && pos_old < pos_write && pos_write < pos_dec);
}

// ---------------------------------------------------------------------------
// Pass 3: Pre-send Handoff Barriers (`guide/src/isolation-and-sending.md#exclusive-ownership-transfer-with-sending`; historical design archive: `book/handoff.md`)
// ---------------------------------------------------------------------------

#[test]
fn handoff_pass_retires_hidden_cyclic_alias_before_flush_and_promotes_leaves() {
    let mut m = MirModule::new("handoff_ring");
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

    // A `par let` child takes the node by transfer, as `submit` did in the
    // historical design archive `book/handoff.md`.
    let mut b = MirBuilder::new_function(
        m.next_func_id(),
        "submit",
        vec![
            (Some("scope".into()), MirType::RawPtr, Span::DUMMY),
            (Some("name".into()), MirType::String, Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );

    let a = b.new_local(
        MirType::Class(node_cid),
        false,
        Some("a".into()),
        Span::DUMMY,
    );
    let b_alias = b.new_local(
        MirType::Class(node_cid),
        false,
        Some("b".into()),
        Span::DUMMY,
    );

    b.assign(
        a,
        Rvalue::AllocClass {
            class_id: node_cid,
            fields: vec![Operand::copy_local(LocalId::new(2))],
        },
        Span::DUMMY,
    );
    b.assign(
        b_alias,
        Rvalue::AllocClass {
            class_id: node_cid,
            fields: vec![Operand::copy_local(LocalId::new(2))],
        },
        Span::DUMMY,
    );

    let bb_ok = b.new_block();
    let bb_printed = b.new_block();
    let bb_err = b.new_block();
    let bb_cancel = b.new_block();
    b.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(node_child)),
            Operand::move_local(a),
        ],
        None,
        bb_ok,
        Some(bb_err),
        Some(bb_cancel),
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 2,
                mode: HandoffMode::Transfer,
                aliases: vec![b_alias],
                relies_on_drain: false,
            }],
        }),
        Span::DUMMY,
    );

    // ok: print(name), return
    b.switch_to_block(bb_ok);
    b.call(
        MirCallee::runtime(symbols::RT_PRINT_STR),
        vec![Operand::copy_local(LocalId::new(2))],
        None,
        bb_printed,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb_printed);
    b.ret(Span::DUMMY);

    b.switch_to_block(bb_err);
    b.propagate_error(None, Span::DUMMY);

    b.switch_to_block(bb_cancel);
    b.propagate_cancel(Span::DUMMY);

    let fid = m.add_function(b.finish());
    let stats = run_module_pipeline(&mut m).expect("full pipeline on cyclic ring send must verify");

    assert_eq!(stats.handoff.sites_lowered, 1);
    assert_eq!(stats.handoff.aliases_retired, 1);
    assert_eq!(stats.handoff.flushes_inserted, 1);
    assert_eq!(stats.handoff.make_shared_leaves_inserted, 1);

    let dump = format_function(&m, m.function(fid).unwrap());
    // Exact barrier ordering in bb0:
    // Move(a) -> RcDec(b, cyclic=true) -> StorageDead(b) -> FlushSuspects -> MakeSharedLeaves -> rt_scope_spawn!
    let pos_msg = dump.find("= Move(_3);").expect("private outgoing slot");
    let pos_dec_b = dump
        .find("RcDec(_4, cyclic=true);")
        .expect("retire alias b");
    let pos_dead_b = dump.find("StorageDead(_4);").expect("StorageDead(b)");
    let pos_flush = dump.find("FlushSuspects;").expect("FlushSuspects");
    let pos_leaves = dump.find("MakeSharedLeaves(").expect("MakeSharedLeaves");
    let pos_send = dump
        .find("call runtime::rt_scope_spawn")
        .expect("rt_scope_spawn");
    assert!(
        pos_msg < pos_dec_b
            && pos_dec_b < pos_dead_b
            && pos_dead_b < pos_flush
            && pos_flush < pos_leaves
            && pos_leaves < pos_send,
        "barrier order violated:\n{dump}"
    );
}

#[test]
fn handoff_pass_distinguishes_acyclic_direct_vs_cycle_owned_buffer_vs_share_copy() {
    let mut m = MirModule::new("handoff_variants");
    let text_child = child_taking(&mut m, MirType::String);
    let texts_child = child_taking(&mut m, MirType::array(MirType::String));

    // 1. Acyclic byte buffer (`String`), `relies_on_drain = false` -> NO FlushSuspects, NO MakeSharedLeaves!
    let mut b1 = MirBuilder::new_function(
        m.next_func_id(),
        "send_direct_string",
        vec![
            (Some("scope".into()), MirType::RawPtr, Span::DUMMY),
            (Some("buf".into()), MirType::String, Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok1 = b1.new_block();
    let bb_ok1_cancelled = b1.new_block();
    b1.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(text_child)),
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

    let mut f1 = b1.finish();
    let s1 = run_handoff_lowering(&m, &mut f1);
    verify_function(&m, &f1).expect("acyclic direct send verifies");
    assert_eq!(s1.flushes_inserted, 0);
    assert_eq!(s1.make_shared_leaves_inserted, 0);
    assert_eq!(s1.make_shared_inserted, 0);

    // 2. Acyclic byte buffer relying on dead ring drain (`relies_on_drain = true`) -> MUST emit FlushSuspects!
    let mut b2 = MirBuilder::new_function(
        m.next_func_id(),
        "send_ring_owned_string",
        vec![
            (Some("scope".into()), MirType::RawPtr, Span::DUMMY),
            (Some("buf".into()), MirType::String, Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok2 = b2.new_block();
    let bb_ok2_cancelled = b2.new_block();
    b2.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(text_child)),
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
                aliases: vec![],
                relies_on_drain: true,
            }],
        }),
        Span::DUMMY,
    );
    b2.switch_to_block(bb_ok2_cancelled);
    b2.propagate_cancel(Span::DUMMY);
    b2.switch_to_block(bb_ok2);
    b2.ret(Span::DUMMY);

    let mut f2 = b2.finish();
    let s2 = run_handoff_lowering(&m, &mut f2);
    verify_function(&m, &f2).expect("ring-owned buffer send verifies");
    assert_eq!(s2.flushes_inserted, 1);

    // 3. Shared copy (`ShareCopy`) of `[String]` into child -> emits MakeShared, NO FlushSuspects!
    let mut b3 = MirBuilder::new_function(
        m.next_func_id(),
        "copy_strings_to_child",
        vec![
            (Some("scope".into()), MirType::RawPtr, Span::DUMMY),
            (
                Some("items".into()),
                MirType::array(MirType::String),
                Span::DUMMY,
            ),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok3 = b3.new_block();
    let bb_ok3_cancelled = b3.new_block();
    b3.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(texts_child)),
            Operand::copy_local(LocalId::new(2)),
        ],
        None,
        bb_ok3,
        None,
        Some(bb_ok3_cancelled),
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 2,
                mode: HandoffMode::ShareCopy,
                aliases: vec![],
                relies_on_drain: false,
            }],
        }),
        Span::DUMMY,
    );
    // The sender keeps its own claim on either exit.
    b3.switch_to_block(bb_ok3_cancelled);
    b3.rc_dec(LocalId::new(2), false, Span::DUMMY);
    b3.propagate_cancel(Span::DUMMY);
    b3.switch_to_block(bb_ok3);
    b3.rc_dec(LocalId::new(2), false, Span::DUMMY);
    b3.ret(Span::DUMMY);

    let mut f3 = b3.finish();
    let s3 = run_handoff_lowering(&m, &mut f3);
    verify_function(&m, &f3).expect("share copy verifies");
    assert_eq!(s3.flushes_inserted, 0);
    assert_eq!(s3.make_shared_inserted, 1);
    assert!(format_function(&m, &f3).contains("MakeShared(_2);"));
    let _ = verify_module(&m);
}

#[test]
fn arc_moves_only_the_final_operand_of_a_repeated_value() {
    use finch_mir::StatementKind;

    let module = MirModule::new("repeated_use");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "triple",
        vec![(Some("s".into()), MirType::String, Span::DUMMY)],
        MirType::Tuple(vec![MirType::String; 3]),
        Span::DUMMY,
    );
    let s = LocalId::new(1);
    let alias = b.new_temp(MirType::String, None, Span::DUMMY);
    b.assign(alias, Rvalue::Use(Operand::copy_local(s)), Span::DUMMY);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Aggregate {
            kind: AggregateKind::Tuple,
            operands: vec![
                Operand::copy_local(s),
                Operand::copy_local(alias),
                Operand::copy_local(s),
            ],
        },
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let mut f = b.finish();
    let stats = run_arc_elaboration(&module, &mut f);
    verify_function(&module, &f).expect("every use must precede the move of its local");
    // Both the assignment and the first tuple element retain s. The tuple
    // consumes alias and s in that order, even in a backwards block walk.
    assert_eq!(stats.rc_incs_inserted, 2);
    assert_eq!(stats.copies_promoted_to_moves, 2);
    assert_eq!(stats.rc_decs_inserted, 0);
    let operands = f.blocks[0]
        .statements
        .iter()
        .find_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                value: Rvalue::Aggregate { operands, .. },
                ..
            } => Some(operands),
            _ => None,
        })
        .expect("tuple assignment");
    assert_eq!(
        operands,
        &[
            Operand::copy_local(s),
            Operand::move_local(alias),
            Operand::move_local(s)
        ]
    );
}

#[test]
fn arc_preserves_an_alias_until_its_handoff_retires_it() {
    let mut module = MirModule::new("handoff_copy");
    let text_child = child_taking(&mut module, MirType::String);
    let mut b = MirBuilder::new_function(
        module.next_func_id(),
        "send_copy",
        vec![
            (None, MirType::RawPtr, Span::DUMMY),
            (None, MirType::String, Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let source = LocalId::new(2);
    let outgoing = b.new_temp(MirType::String, None, Span::DUMMY);
    // The handoff metadata is the only remaining use of source. Promoting
    // this copy would leave the handoff trying to release a moved local.
    b.assign(
        outgoing,
        Rvalue::Use(Operand::copy_local(source)),
        Span::DUMMY,
    );
    let done = b.new_block();
    let done_cancelled = b.new_block();
    b.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(text_child)),
            Operand::move_local(outgoing),
        ],
        None,
        done,
        None,
        Some(done_cancelled),
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 2,
                mode: HandoffMode::Transfer,
                aliases: vec![source],
                relies_on_drain: false,
            }],
        }),
        Span::DUMMY,
    );
    b.switch_to_block(done_cancelled);
    b.propagate_cancel(Span::DUMMY);
    b.switch_to_block(done);
    b.ret(Span::DUMMY);
    module.add_function(b.finish());
    let stats = run_module_pipeline(&mut module).expect("copy remains live until retirement");
    assert_eq!(stats.arc.rc_incs_inserted, 1);
    assert_eq!(stats.arc.copies_promoted_to_moves, 0);
    assert_eq!(stats.handoff.aliases_retired, 1);
}
