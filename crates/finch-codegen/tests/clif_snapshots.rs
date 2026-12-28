//! CLIF IR snapshot & structural verification tests matching historical design archive: `book/cranelift.md`.

use finch_abi::{TypeFlags, symbols};
use finch_codegen::{CodegenOptions, EntryMode, dump_clif, dump_clif_with_options};
use finch_diagnostics::Span;
use finch_mir::{
    AggregateKind, BinaryOp, Borrow, ClassKind, EnumVariantDef, FieldDef, FuncId, HandoffArg,
    HandoffMeta, HandoffMode, LocalId, MarkUse, MirBuilder, MirCallee, MirConst, MirModule,
    MirType, Operand, PipelineOptions, Place, Rvalue, StatementKind, TraitId, run_module_passes,
    run_module_pipeline,
};

/// A trap of Finch carries its reason from the trap table as its code.
const INVALID_STATUS_TRAP: &str = "trap user10";

#[test]
fn clif_snapshot_checked_vs_wrapping_arithmetic() {
    let mut m = MirModule::new("arith_clif");

    // Checked: add_checked(a, b) = a + b
    let mut b1 = MirBuilder::new_function(
        FuncId::new(0),
        "add_checked",
        vec![
            (Some("a".into()), MirType::i64(), Span::DUMMY),
            (Some("b".into()), MirType::i64(), Span::DUMMY),
        ],
        MirType::i64(),
        Span::DUMMY,
    );
    b1.func_mut().is_cancellable = false;
    b1.assign(
        LocalId::RETURN_PLACE,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::copy_local(LocalId::new(1)),
            rhs: Operand::copy_local(LocalId::new(2)),
        },
        Span::DUMMY,
    );
    b1.ret(Span::DUMMY);
    m.add_function(b1.finish());

    // Wrapping: add_wrap(a, b) = a &+ b
    let mut b2 = MirBuilder::new_function(
        FuncId::new(1),
        "add_wrap",
        vec![
            (Some("a".into()), MirType::i64(), Span::DUMMY),
            (Some("b".into()), MirType::i64(), Span::DUMMY),
        ],
        MirType::i64(),
        Span::DUMMY,
    );
    b2.func_mut().is_cancellable = false;
    b2.assign(
        LocalId::RETURN_PLACE,
        Rvalue::BinaryOp {
            op: BinaryOp::WrapAdd,
            lhs: Operand::copy_local(LocalId::new(1)),
            rhs: Operand::copy_local(LocalId::new(2)),
        },
        Span::DUMMY,
    );
    b2.ret(Span::DUMMY);
    m.add_function(b2.finish());

    let clif = dump_clif(&m).expect("CLIF dump should succeed");
    let checked_section = clif
        .split("; === add_wrap ===")
        .next()
        .expect("checked section");
    let wrap_section = clif
        .split("; === add_wrap ===")
        .nth(1)
        .expect("wrap section");

    assert!(
        checked_section.contains("sadd_overflow"),
        "checked add must emit sadd_overflow:\n{checked_section}"
    );
    assert!(
        checked_section.contains("trapnz") && checked_section.contains("int_ovf"),
        "checked add must trap on overflow:\n{checked_section}"
    );

    assert!(
        wrap_section.contains("iadd "),
        "wrapping add must emit iadd:\n{wrap_section}"
    );
    assert!(
        !wrap_section.contains("sadd_overflow") && !wrap_section.contains("trapnz"),
        "wrapping add must NOT emit overflow traps:\n{wrap_section}"
    );
}

#[test]
fn clif_snapshot_diamond_cfg_produces_block_argument() {
    let mut m = MirModule::new("diamond");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "choose",
        vec![(Some("cond".into()), MirType::Bool, Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;
    let res = b.new_local(MirType::i64(), true, Some("res".into()), Span::DUMMY);
    let bb_then = b.new_block();
    let bb_else = b.new_block();
    let bb_join = b.new_block();

    b.switch_int(
        Operand::copy_local(LocalId::new(1)),
        vec![(1, bb_then)],
        bb_else,
        Span::DUMMY,
    );

    b.switch_to_block(bb_then);
    b.assign(res, Rvalue::Use(Operand::const_i64(10)), Span::DUMMY);
    b.goto(bb_join, Span::DUMMY);

    b.switch_to_block(bb_else);
    b.assign(res, Rvalue::Use(Operand::const_i64(20)), Span::DUMMY);
    b.goto(bb_join, Span::DUMMY);

    b.switch_to_block(bb_join);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(res)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);
    m.add_function(b.finish());

    let clif = dump_clif(&m).expect("diamond CLIF should verify");
    // Cranelift SSA builder inserts a block argument on the join block for `res`.
    assert!(
        clif.contains("block3(v"),
        "diamond join block should receive SSA block param:\n{clif}"
    );
}

#[test]
fn clif_snapshot_optimized_array_sum_loop_shape() {
    // Matches historical design archive: `book/cranelift.md#an-array-cursor-as-a-loop`:
    // entry -> header(index, total) with checked_add, back-edge PollCheck, and zero cursor allocation.
    let mut m = MirModule::new("array_sum_loop");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "sum_array",
        vec![(
            Some("arr".into()),
            MirType::array(MirType::i64()),
            Span::DUMMY,
        )],
        MirType::i64(),
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;

    let len = b.new_temp(MirType::i64(), Some("len".into()), Span::DUMMY);
    let idx = b.new_local(MirType::i64(), true, Some("idx".into()), Span::DUMMY);
    let total = b.new_local(MirType::i64(), true, Some("total".into()), Span::DUMMY);
    let cond = b.new_temp(MirType::Bool, Some("cond".into()), Span::DUMMY);
    let item = b.new_temp(MirType::i64(), Some("item".into()), Span::DUMMY);

    let bb_after_len = b.new_block();
    let bb_header = b.new_block();
    let bb_body = b.new_block();
    let bb_done = b.new_block();

    b.call(
        MirCallee::runtime(symbols::RT_ARRAY_LEN),
        vec![Operand::copy_local(LocalId::new(1))],
        Some(Place::local(len)),
        bb_after_len,
        None,
        None,
        false,
        Span::DUMMY,
    );

    b.switch_to_block(bb_after_len);
    b.assign(idx, Rvalue::Use(Operand::const_i64(0)), Span::DUMMY);
    b.assign(total, Rvalue::Use(Operand::const_i64(0)), Span::DUMMY);
    b.goto(bb_header, Span::DUMMY);

    b.switch_to_block(bb_header);
    b.assign(
        cond,
        Rvalue::BinaryOp {
            op: BinaryOp::Lt,
            lhs: Operand::copy_local(idx),
            rhs: Operand::copy_local(len),
        },
        Span::DUMMY,
    );
    b.switch_int(
        Operand::move_local(cond),
        vec![(1, bb_body)],
        bb_done,
        Span::DUMMY,
    );

    b.switch_to_block(bb_body);
    b.assign(
        item,
        Rvalue::Use(Operand::Copy(Place::local(LocalId::new(1)).index(idx))),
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
    b.assign(
        idx,
        Rvalue::BinaryOp {
            op: BinaryOp::WrapAdd,
            lhs: Operand::copy_local(idx),
            rhs: Operand::const_i64(1),
        },
        Span::DUMMY,
    );
    b.poll_check(Span::DUMMY);
    b.goto(bb_header, Span::DUMMY);

    b.switch_to_block(bb_done);
    b.rc_dec(LocalId::new(1), false, Span::DUMMY);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(total)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);
    m.add_function(b.finish());

    let clif = dump_clif(&m).expect("array sum loop CLIF should verify");
    assert!(
        clif.contains("sadd_overflow"),
        "checked sum add missing:\n{clif}"
    );
    assert!(
        clif.contains("rt_poll_check"),
        "back-edge poll check missing:\n{clif}"
    );
    assert!(
        !clif.contains("rt_alloc_obj"),
        "optimized array loop must have ZERO cursor allocation:\n{clif}"
    );
}

#[test]
fn discarded_aggregate_still_gets_a_full_result_slot() {
    // MIR permits a missing destination when the caller ignores the result.
    // A five-word tuple still needs a full 40 bytes for every calling convention.
    for cancellable in [false, true] {
        let mut module = MirModule::new("ignored_result");
        let span = Span::DUMMY;
        let wide = MirType::Tuple(vec![MirType::i64(); 5]);
        let mut producer = MirBuilder::new_function(
            FuncId::new(0),
            "wide",
            vec![(None, MirType::i64(), span)],
            wide.clone(),
            span,
        );
        producer.func_mut().is_cancellable = cancellable;
        producer.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Aggregate {
                kind: AggregateKind::Tuple,
                operands: vec![Operand::copy_local(LocalId::new(1)); 5],
            },
            span,
        );
        producer.ret(span);
        let id = module.add_function(producer.finish());
        let table = module.add_witness_table(
            "wide_int",
            TraitId::new(1),
            MirType::i64(),
            vec![id],
            TypeFlags::SHAREABLE,
        );
        let function = MirType::FnPtr {
            params: vec![MirType::i64()],
            ret: Box::new(wide.clone()),
        };
        let closure = MirType::Closure {
            params: vec![MirType::i64()],
            ret: Box::new(wide),
            is_send: false,
        };
        let mut caller = MirBuilder::new_function(
            FuncId::new(1),
            "discard",
            vec![(None, function, span), (None, closure, span)],
            MirType::Void,
            span,
        );
        caller.func_mut().is_cancellable = cancellable;
        let cancel = cancellable.then(|| caller.new_block());
        // A closure call always has an outcome record and its edge, so the
        // round without cancellation measures the three other calls alone.
        let mut callees = vec![
            MirCallee::Direct(id),
            MirCallee::Witness { table, slot: 0 },
            MirCallee::FnPtr(Place::local(LocalId::new(1))),
        ];
        if cancellable {
            callees.push(MirCallee::Closure(Place::local(LocalId::new(2))));
        }
        let calls = callees.len();
        for callee in callees {
            let next = caller.new_block();
            caller.call(
                callee,
                vec![Operand::const_i64(1)],
                None,
                next,
                None,
                cancel,
                false,
                span,
            );
            caller.switch_to_block(next);
        }
        caller.ret(span);
        if let Some(cancel) = cancel {
            caller.switch_to_block(cancel);
            caller.propagate_cancel(span);
        }
        module.add_function(caller.finish());
        // Native code calls a closure by lending it the environment.
        let lending = PipelineOptions {
            optimize: true,
            borrow: Borrow::All,
        };
        run_module_passes(&mut module, lending).expect("apply ARC to the closure parameter");

        let clif = dump_clif(&module).expect("discarded calls lower to valid CLIF");
        let caller = clif.split_once("; === discard ===").expect("caller").1;
        // Cancellable calls add the 16-byte outcome header and round up to 16.
        // All the sequential calls reuse a single full-sized result slot (`ss1`).
        let slot = if cancellable {
            "explicit_slot 64"
        } else {
            "explicit_slot 40"
        };
        assert_eq!(
            caller.matches(slot).count(),
            1,
            "expected 1 reused {slot}:\n{caller}"
        );
        assert_eq!(
            caller.matches("stack_addr.i64 ss1").count(),
            calls,
            "all {calls} discarded calls must pass full result slot ss1:\n{caller}"
        );
    }
}

#[test]
fn clif_snapshot_witness_indirect_call() {
    let mut m = MirModule::new("witness_and_outcomes");

    // Concrete trait method: `impl_score(self: Int) -> Int` (ThreeExit)
    let mut bm = MirBuilder::new_function(
        FuncId::new(0),
        "impl_score",
        vec![(Some("x".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    bm.func_mut().is_cancellable = true;
    bm.assign(
        LocalId::RETURN_PLACE,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::copy_local(LocalId::new(1)),
            rhs: Operand::const_i64(1),
        },
        Span::DUMMY,
    );
    bm.ret(Span::DUMMY);
    let method_fid = m.add_function(bm.finish());

    let wt_id = m.add_witness_table(
        "witness$Int$Scorable",
        TraitId::new(7),
        MirType::i64(),
        vec![method_fid],
        TypeFlags::SHAREABLE,
    );

    // Caller invoking via WitnessTable slot 0 (historical design archive: `book/cranelift.md`)
    let mut bc = MirBuilder::new_function(
        FuncId::new(1),
        "call_witness",
        vec![(Some("v".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    bc.func_mut().is_cancellable = true;
    let bb_ok = bc.new_block();
    let bb_cancel = bc.new_block();
    bc.call(
        MirCallee::Witness {
            table: wt_id,
            slot: 0,
        },
        vec![Operand::copy_local(LocalId::new(1))],
        Some(Place::local(LocalId::RETURN_PLACE)),
        bb_ok,
        None,
        Some(bb_cancel),
        false,
        Span::DUMMY,
    );
    bc.switch_to_block(bb_ok);
    bc.ret(Span::DUMMY);
    bc.switch_to_block(bb_cancel);
    bc.propagate_cancel(Span::DUMMY);
    m.add_function(bc.finish());

    let opts = CodegenOptions::host()
        .unwrap()
        .with_entry_mode(EntryMode::Library);
    let clif = dump_clif_with_options(&m, &opts).expect("witness CLIF should verify");

    assert!(
        clif.contains("call_indirect"),
        "expected call_indirect:\n{clif}"
    );
    // The caller keeps the outcome record in its own frame.
    assert!(
        !clif.contains("rt_outcome_"),
        "the outcome record must not come from the heap:\n{clif}"
    );
    assert!(
        clif.contains(INVALID_STATUS_TRAP),
        "expected invalid CallStatus trap:\n{clif}"
    );
}

#[test]
fn clif_snapshot_two_sends_differing_only_in_reaches_cycle() {
    // Matches historical design archive: `book/cranelift.md` line 176:
    // "two sends differing only in `reaches_cycle`"
    let mut m = MirModule::new("handoff_clif");

    let acyclic_class = m.add_class(
        "AcyclicMsg",
        vec![FieldDef::immutable("x", MirType::i64())],
        false,
        false,
        false,
        true,
        ClassKind::User,
        Span::DUMMY,
    );
    let cyclic_class = m.add_class(
        "CyclicMsg",
        vec![FieldDef::immutable("x", MirType::i64())],
        false,
        true,
        true,
        true,
        ClassKind::User,
        Span::DUMMY,
    );
    // Each message moves into a `par let` child that takes it after its scope.
    let mut child_taking = |name, class| {
        let mut child = MirBuilder::new_function(
            m.next_func_id(),
            name,
            vec![
                (None, MirType::RawPtr, Span::DUMMY),
                (None, MirType::Class(class), Span::DUMMY),
            ],
            MirType::Void,
            Span::DUMMY,
        );
        child.ret(Span::DUMMY);
        m.add_function(child.finish())
    };
    let acyclic_child = child_taking("take_acyclic", acyclic_class);
    let cyclic_child = child_taking("take_cyclic", cyclic_class);

    // Function 1: send acyclic message -> NO `rt_flush_suspects`!
    let mut b1 = MirBuilder::new_function(
        m.next_func_id(),
        "send_acyclic",
        vec![
            (Some("scope".into()), MirType::RawPtr, Span::DUMMY),
            (
                Some("msg".into()),
                MirType::Class(acyclic_class),
                Span::DUMMY,
            ),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb1_done = b1.new_block();
    let bb1_done_cancelled = b1.new_block();
    b1.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(acyclic_child)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb1_done,
        None,
        Some(bb1_done_cancelled),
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
    b1.switch_to_block(bb1_done_cancelled);
    b1.propagate_cancel(Span::DUMMY);
    b1.switch_to_block(bb1_done);
    b1.ret(Span::DUMMY);
    m.add_function(b1.finish());

    // Function 2: send cyclic message -> MUST emit `rt_flush_suspects`!
    let mut b2 = MirBuilder::new_function(
        m.next_func_id(),
        "send_cyclic",
        vec![
            (Some("scope".into()), MirType::RawPtr, Span::DUMMY),
            (
                Some("msg".into()),
                MirType::Class(cyclic_class),
                Span::DUMMY,
            ),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb2_done = b2.new_block();
    let bb2_done_cancelled = b2.new_block();
    b2.publish(
        MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::Const(MirConst::FnPtr(cyclic_child)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb2_done,
        None,
        Some(bb2_done_cancelled),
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
    b2.switch_to_block(bb2_done_cancelled);
    b2.propagate_cancel(Span::DUMMY);
    b2.switch_to_block(bb2_done);
    b2.ret(Span::DUMMY);
    m.add_function(b2.finish());

    run_module_pipeline(&mut m).expect("MIR pipeline should succeed");
    let clif = dump_clif(&m).expect("handoff CLIF should verify");

    let acyclic_ir = clif
        .split("; === send_acyclic ===")
        .nth(1)
        .unwrap()
        .split("; === send_cyclic ===")
        .next()
        .unwrap();
    let cyclic_ir = clif.split("; === send_cyclic ===").nth(1).unwrap();

    assert!(
        !acyclic_ir.contains("rt_flush_suspects"),
        "acyclic send should omit rt_flush_suspects:\n{acyclic_ir}"
    );
    assert!(
        cyclic_ir.contains("rt_flush_suspects"),
        "cyclic send must emit rt_flush_suspects:\n{cyclic_ir}"
    );
}

#[test]
fn clif_snapshot_typedesc_hooks_destroy_visit_promote_and_drop() {
    let mut m = MirModule::new("desc_hooks");
    let leaf_cid = m.add_class(
        "Leaf",
        vec![FieldDef::immutable("x", MirType::i64())],
        false,
        false,
        false,
        true,
        ClassKind::User,
        Span::DUMMY,
    );
    let node_cid = m.add_class(
        "Holder",
        vec![
            FieldDef::immutable("child", MirType::Class(leaf_cid)),
            FieldDef::weak("back", MirType::Class(leaf_cid)),
        ],
        true,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    let mut b_drop = MirBuilder::new_function(
        FuncId::new(0),
        "holder_drop",
        vec![(Some("self".into()), MirType::Class(node_cid), Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    b_drop.func_mut().is_cancellable = false;
    b_drop.rc_dec(LocalId::new(1), false, Span::DUMMY);
    b_drop.ret(Span::DUMMY);
    let drop_fid = m.add_function(b_drop.finish());
    m.classes[node_cid.index()].drop_fn = Some(drop_fid);

    let clif = dump_clif(&m).expect("descriptor hooks CLIF should verify");
    assert!(
        clif.contains("__finch_class_1_Holder__drop_hook"),
        "missing drop_hook thunk:\n{clif}"
    );
    assert!(
        clif.contains("__finch_class_1_Holder__destroy_fields"),
        "missing destroy_fields hook:\n{clif}"
    );
    assert!(
        clif.contains("__finch_class_1_Holder__visit_strong"),
        "missing visit_strong hook:\n{clif}"
    );
    assert!(
        clif.contains("__finch_class_1_Holder__promote_children"),
        "missing promote_children hook:\n{clif}"
    );
    // `drop_hook` elides `RcDec(self)` so `holder_drop` never calls `rt_rc_dec_*` on dead `self`.
    let holder_drop_ir = clif.split("; === holder_drop ===").nth(1).unwrap();
    assert!(
        !holder_drop_ir.contains("rt_rc_dec"),
        "drop_fn must not emit rt_rc_dec on self:\n{holder_drop_ir}"
    );
}

#[test]
fn clif_snapshot_void_dest_runtime_call_dispatches_cancel_status() {
    // Regression test: `lower_scoped` passes `dest = Some(acquired: Void)` for
    // `rt_mutex_lock` / `rt_semaphore_acquire`. Codegen must dispatch `CallStatus::Cancel`
    // to `cancel_bb` rather than falling through to `ok_bb` and unlocking an unowned lock.
    let mut m = MirModule::new("void_dest_cancel_clif");
    let semaphore = m.add_opaque("Semaphore", true, true, false, false, false);
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "acquire_cancel",
        vec![(
            Some("sem".into()),
            MirType::OpaqueHandle(semaphore),
            Span::DUMMY,
        )],
        MirType::Void,
        Span::DUMMY,
    );
    b.func_mut().locals[1].is_borrowed = true;
    b.func_mut().is_cancellable = true;
    let acquired = b.new_temp(MirType::Void, Some("acquired".into()), Span::DUMMY);
    let bb_ok = b.new_block();
    let bb_cancel = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_SEMAPHORE_ACQUIRE),
        vec![Operand::copy_local(LocalId::new(1))],
        Some(Place::local(acquired)),
        bb_ok,
        None,
        Some(bb_cancel),
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb_ok);
    b.ret(Span::DUMMY);
    b.switch_to_block(bb_cancel);
    b.propagate_cancel(Span::DUMMY);
    m.add_function(b.finish());

    let opts = CodegenOptions::host()
        .unwrap()
        .with_entry_mode(EntryMode::Library);
    let clif = dump_clif_with_options(&m, &opts).expect("void-dest cancel CLIF should verify");

    assert!(
        clif.contains("rt_semaphore_acquire"),
        "expected rt_semaphore_acquire call:\n{clif}"
    );
    assert!(
        clif.contains("icmp eq")
            && clif.contains("icmp.i8 eq")
            && clif.contains(INVALID_STATUS_TRAP),
        "expected CallStatus dispatch and invalid status trap for Void-dest acquire:\n{clif}"
    );
}

#[test]
fn clif_snapshot_rt_string_cmp_returns_i32() {
    // Regression test: `rt_string_cmp` returns `i32` (not `i8`); lowering a call
    // storing its result into a `MirType::i32()` local must verify cleanly without
    // panicking in Cranelift `FunctionBuilder::def_var`.
    let mut m = MirModule::new("string_cmp_clif");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "cmp_strings",
        vec![
            (Some("a".into()), MirType::String, Span::DUMMY),
            (Some("b".into()), MirType::String, Span::DUMMY),
        ],
        MirType::Bool,
        Span::DUMMY,
    );
    let cmp_i32 = b.new_temp(MirType::i32(), Some("cmp".into()), Span::DUMMY);
    let bb_next = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_STRING_CMP),
        vec![
            Operand::move_local(LocalId::new(1)),
            Operand::move_local(LocalId::new(2)),
        ],
        Some(Place::local(cmp_i32)),
        bb_next,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb_next);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::BinaryOp {
            op: BinaryOp::Lt,
            lhs: Operand::move_local(cmp_i32),
            rhs: Operand::Const(finch_mir::MirConst::Int {
                value: 0,
                bits: 32,
                signed: true,
            }),
        },
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);
    m.add_function(b.finish());

    let opts = CodegenOptions::host()
        .unwrap()
        .with_entry_mode(EntryMode::Library);
    let clif = dump_clif_with_options(&m, &opts).expect("rt_string_cmp CLIF should verify");

    assert!(
        clif.contains("rt_string_cmp") && clif.contains("-> i32"),
        "expected rt_string_cmp returning i32:\n{clif}"
    );
}

#[test]
fn capturing_clif_preserves_object_bytes_and_emission_order() {
    let opts = CodegenOptions::host()
        .unwrap()
        .with_entry_mode(EntryMode::DirectMain);
    for cancellable in [false, true] {
        let mut module = MirModule::new("capture");
        module.add_class(
            "Label",
            vec![FieldDef::immutable("name", MirType::String)],
            false,
            false,
            false,
            false,
            ClassKind::User,
            Span::DUMMY,
        );
        let mut b = MirBuilder::new_function(
            FuncId::new(0),
            "finch_main",
            vec![],
            MirType::Void,
            Span::DUMMY,
        );
        b.func_mut().is_cancellable = cancellable;
        b.ret(Span::DUMMY);
        module.entry_fn = Some(module.add_function(b.finish()));

        let native = finch_codegen::compile_module(&module, &opts).expect("native compilation");
        let captured =
            finch_codegen::compile_module(&module, &opts.clone().with_capture_clif(true))
                .expect("compilation with CLIF dump");
        assert!(native.clif_ir.is_none());
        assert_eq!(native.object_bytes, captured.object_bytes);
        let dump = captured.clif_ir.expect("named functions");
        let symbols: Vec<_> = dump
            .lines()
            .filter_map(|line| line.strip_prefix("; === ")?.strip_suffix(" ==="))
            .collect();
        assert_eq!(
            symbols,
            [
                "__finch_class_0_Label__destroy_fields",
                "__finch_class_0_Label__visit_strong",
                "__finch_class_0_Label__promote_children",
                "finch_main",
                "__finch_entry_trampoline",
                "main",
            ]
        );
    }
}

#[test]
fn clif_snapshot_static_strings_large_memmove_and_enum_walk_switch() {
    let mut m = MirModule::new("codegen_wave3c");

    // 1. Class + 4-ARC-variant enum inside a Holder class so generated `destroy_fields`
    //    walks an enum with `arc_variants.len() == 4 > 2` via `Switch` (`br_table`).
    let box_cid = m.add_class(
        "Boxed",
        vec![FieldDef::immutable("v", MirType::i64())],
        false,
        false,
        false,
        true,
        ClassKind::User,
        Span::DUMMY,
    );
    let quad_eid = m.add_enum(
        "QuadArc",
        vec![
            finch_mir::EnumVariantDef::new(0, "a", vec![MirType::Class(box_cid)]),
            finch_mir::EnumVariantDef::new(1, "b", vec![MirType::String]),
            finch_mir::EnumVariantDef::new(2, "c", vec![MirType::Class(box_cid)]),
            finch_mir::EnumVariantDef::new(3, "d", vec![MirType::String]),
        ],
        false,
        false,
        false,
        Span::DUMMY,
    );
    m.add_class(
        "QuadHolder",
        vec![FieldDef::immutable("quad", MirType::Enum(quad_eid))],
        false,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    // 2. 200-byte struct (`25 * 8 > 128`) copied between locals -> must emit `Memmove` LibCall.
    let big_sid = m.add_struct(
        "Big200",
        (0..25)
            .map(|i| FieldDef::immutable(format!("f{i}"), MirType::i64()))
            .collect(),
        true,
        false,
        false,
        Span::DUMMY,
    );

    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "exercise",
        vec![(Some("in_big".into()), MirType::Struct(big_sid), Span::DUMMY)],
        MirType::Struct(big_sid),
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;
    // Four distinct literals, without MIR optimization.
    for lit in ["alpha", "beta", "gamma", "delta"] {
        let s = b.new_temp(MirType::String, None, Span::DUMMY);
        b.assign(s, Rvalue::Use(Operand::const_str(lit)), Span::DUMMY);
        b.rc_dec(s, true, Span::DUMMY);
    }
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(LocalId::new(1))),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);
    m.add_function(b.finish());

    let clif = dump_clif(&m).expect("wave3c CLIF should verify");
    let quad_destroy = clif
        .split("; === __finch_class_1_QuadHolder__destroy_fields ===")
        .nth(1)
        .unwrap()
        .split("; ===")
        .next()
        .unwrap();
    assert!(
        quad_destroy.contains("br_table"),
        "4-variant ARC enum walk must emit jump-table Switch (br_table):\n{quad_destroy}"
    );

    let exercise = clif
        .split("; === exercise ===")
        .nth(1)
        .unwrap()
        .split("; ===")
        .next()
        .unwrap();
    assert_eq!(
        exercise.matches("explicit_slot 8").count(),
        0,
        "a text literal is an address in the program:\n{exercise}"
    );
    assert!(
        exercise.contains("%Memmove"),
        ">128-byte struct copies must emit %Memmove libcall instead of unrolled loads/stores:\n{exercise}"
    );
}

/// The only closures that native code knows lend their environment. Without
/// the flag of the module the callee would release an environment that the
/// caller never retained, so such a module is refused where it calls one.
#[test]
fn a_closure_call_is_refused_unless_the_module_lends_environments() {
    let span = Span::from_offsets(finch_diagnostics::FileId(0), 40, 46);
    let build = |calls: bool| {
        let mut module = MirModule::new("lending");
        let closure = MirType::Closure {
            params: vec![],
            ret: Box::new(MirType::i64()),
            is_send: false,
        };
        let mut caller = MirBuilder::new_function(
            FuncId::new(0),
            "invoke",
            vec![(None, closure, Span::DUMMY)],
            MirType::i64(),
            Span::DUMMY,
        );
        caller.func_mut().is_cancellable = true;
        if calls {
            let (done, cancel) = (caller.new_block(), caller.new_block());
            caller.call(
                MirCallee::Closure(Place::local(LocalId::new(1))),
                vec![],
                Some(Place::local(LocalId::RETURN_PLACE)),
                done,
                None,
                Some(cancel),
                false,
                span,
            );
            caller.switch_to_block(cancel);
            caller.propagate_cancel(Span::DUMMY);
            caller.switch_to_block(done);
        } else {
            caller.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Use(Operand::const_i64(1)),
                Span::DUMMY,
            );
        }
        caller.ret(Span::DUMMY);
        module.add_function(caller.finish());
        let lending = PipelineOptions {
            optimize: true,
            borrow: Borrow::All,
        };
        run_module_passes(&mut module, lending).expect("pipeline");
        module
    };

    let mut module = build(true);
    assert!(module.lends_receivers);
    dump_clif(&module).expect("a lending module compiles");
    module.lends_receivers = false;
    match dump_clif(&module) {
        Err(finch_codegen::CodegenError::InvalidMir {
            function,
            message,
            span: at,
        }) => {
            assert_eq!(function, "invoke");
            assert!(message.contains("lend their environment"), "{message}");
            assert_eq!(at, span, "the error points at the call");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }

    // A module that neither makes nor calls a closure needs no convention.
    let mut module = build(false);
    module.lends_receivers = false;
    dump_clif(&module).expect("no closure is made or called");
}

/// Making a closure is refused as calling one is, at the place that makes it.
#[test]
fn a_new_closure_is_refused_unless_the_module_lends_environments() {
    let span = Span::from_offsets(finch_diagnostics::FileId(0), 12, 20);
    let mut module = MirModule::new("lending");
    module.lends_receivers = true;
    let mut entry = MirBuilder::new_function(
        FuncId::new(0),
        "entry",
        vec![(None, MirType::RawPtr, Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    entry.func_mut().is_cancellable = true;
    entry.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::const_i64(1)),
        Span::DUMMY,
    );
    entry.ret(Span::DUMMY);
    let entry = module.add_function(entry.finish());
    let closure = MirType::Closure {
        params: vec![],
        ret: Box::new(MirType::i64()),
        is_send: false,
    };
    let mut maker =
        MirBuilder::new_function(FuncId::new(1), "make", vec![], MirType::Void, Span::DUMMY);
    let made = maker.new_temp(closure, None, Span::DUMMY);
    maker.assign(
        made,
        Rvalue::AllocClosure {
            func: entry,
            captures: vec![],
        },
        span,
    );
    maker.rc_dec(made, false, Span::DUMMY);
    maker.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::const_void()),
        Span::DUMMY,
    );
    maker.ret(Span::DUMMY);
    module.add_function(maker.finish());

    dump_clif(&module).expect("a lending module compiles");
    module.lends_receivers = false;
    match dump_clif(&module) {
        Err(finch_codegen::CodegenError::InvalidMir {
            function,
            message,
            span: at,
        }) => {
            assert_eq!(function, "make");
            assert!(message.contains("lend their environment"), "{message}");
            assert_eq!(at, span, "the error points at the new closure");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The tag of an enum is a number. The interpreter refuses any other
/// destination, and native code must not guess a width for one.
#[test]
fn a_discriminant_needs_an_integer_destination() {
    use finch_diagnostics::{BytePos, FileId};
    let at = Span::new(FileId::new(0), BytePos::new(7), BytePos::new(12));
    let build = |destination: MirType| {
        let mut m = MirModule::new("discriminant");
        let choice = m.add_enum(
            "Choice",
            vec![
                EnumVariantDef::new(0, "left", vec![]),
                EnumVariantDef::new(1, "right", vec![MirType::i64()]),
            ],
            true,
            false,
            false,
            Span::DUMMY,
        );
        let mut b = MirBuilder::new_function(
            FuncId::new(0),
            "tag_of",
            vec![(Some("value".into()), MirType::Enum(choice), Span::DUMMY)],
            destination,
            Span::DUMMY,
        );
        b.func_mut().is_cancellable = false;
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Discriminant(Place::local(LocalId::new(1))),
            at,
        );
        b.ret(Span::DUMMY);
        m.add_function(b.finish());
        m
    };

    for (ty, resize) in [
        (MirType::u8(), "ireduce.i8"),
        (MirType::i64(), "uextend.i64"),
    ] {
        let clif = dump_clif(&build(ty)).expect("an integer takes the tag");
        assert!(clif.contains(resize), "expected {resize}:\n{clif}");
    }

    let error = dump_clif(&build(MirType::Bool)).expect_err("a Bool is not a tag");
    let finch_codegen::CodegenError::InvalidMir {
        function,
        message,
        span,
    } = error
    else {
        panic!("expected invalid MIR, got {error}");
    };
    assert_eq!(function, "tag_of");
    assert_eq!(message, "discriminant requires an integer destination");
    assert_eq!(span, at);
}

/// Only a program for `finch fuzz` counts, and only one for `finch test --coverage`
/// tells. The usual program has nothing of both.
#[test]
fn a_place_costs_nothing_unless_somebody_asked_for_it() {
    let module = |mark_use: Option<MarkUse>| {
        let mut module = MirModule::new("places");
        let mut body = MirBuilder::new_function(
            FuncId::new(0),
            "f",
            vec![(None, MirType::i64(), Span::DUMMY)],
            MirType::i64(),
            Span::DUMMY,
        );
        body.func_mut().is_cancellable = false;
        if let Some(mark_use) = mark_use {
            module.mark_use = mark_use;
            module.marks = 8;
            body.emit(StatementKind::Mark(7), Span::DUMMY);
        }
        body.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::copy_local(LocalId::new(1))),
            Span::DUMMY,
        );
        body.ret(Span::DUMMY);
        module.add_function(body.finish());
        dump_clif(&module).unwrap()
    };
    let plain = module(None);
    let (told, counted) = (module(Some(MarkUse::Tell)), module(Some(MarkUse::Count)));
    for name in [symbols::RT_TEST_REACHED, symbols::TEST_COUNTS] {
        assert!(!plain.contains(name), "{plain}");
    }
    assert!(told.contains("brif"), "{told}");
    // A load, an addition that skips zero, and a store. No call and no branch.
    assert!(
        counted.contains("ushr_imm") || counted.contains("ushr"),
        "{counted}"
    );
    assert!(
        !counted.contains("brif") && !counted.contains("call"),
        "{counted}"
    );
    assert!(
        !plain.contains("uload8") && !plain.contains("store"),
        "{plain}"
    );
}
