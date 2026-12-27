//! Deliberately bypass verification. If bad lowering gets through the verifier,
//! execution must still stop at the first observable violation.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use finch_abi::builtins::BuiltinId;
use finch_abi::traps;
use finch_interp::{Execution, FailureKind, Options, run};
use finch_mir::{
    AggregateKind, BlockId, ClassKind, ClosureAbi, EnumVariantDef, FuncId, LocalId, MirBuilder,
    MirCallee, MirConst, MirModule, MirType, Operand, Place, Rvalue, Span, TrapReason,
};

const S: Span = Span::DUMMY;
const RETURN: LocalId = LocalId::RETURN_PLACE;

fn start() -> MirBuilder {
    MirBuilder::new_function(FuncId::new(0), "main", vec![], MirType::Void, S)
}

fn enter(mut module: MirModule, b: MirBuilder, options: Options) -> Execution {
    module.entry_fn = Some(module.add_function(b.finish()));
    run(&module, &options)
}

fn execute(mut b: MirBuilder) -> Execution {
    b.ret(S);
    enter(MirModule::new("check"), b, Options::default())
}

fn rejects(execution: Execution, kind: FailureKind, reason: &str) {
    let failure = execution.status.expect_err("bad MIR ran to completion");
    assert_eq!(failure.kind, kind, "{failure:#?}");
    assert!(failure.message.contains(reason), "{failure:#?}");
    assert!(!failure.stack.is_empty(), "missing failing instruction");
}

#[test]
fn distinguishes_discard_from_void_in_the_iterator_regression() {
    let mut m = MirModule::new("iter");
    let cursor = m.add_class(
        "Cursor",
        vec![],
        false,
        false,
        false,
        false,
        ClassKind::User,
        S,
    );
    let mut iter =
        MirBuilder::new_function(m.next_func_id(), "iter", vec![], MirType::Class(cursor), S);
    iter.assign(
        RETURN,
        Rvalue::AllocClass {
            class_id: cursor,
            fields: vec![],
        },
        S,
    );
    iter.ret(S);
    let callee = m.add_function(iter.finish());
    let call = |dest: Option<MirType>| {
        let mut b = start();
        let ok = b.new_block();
        let slot = dest.map(|ty| b.new_temp(ty, None, S));
        b.call(
            MirCallee::Direct(callee),
            vec![],
            slot.map(Place::local),
            ok,
            None,
            None,
            false,
            S,
        );
        b.switch_to_block(ok);
        if let Some(slot) = slot {
            b.rc_dec(slot, false, S);
        }
        b.ret(S);
        enter(m.clone(), b, Options::default())
    };
    for wrong in [MirType::Void, MirType::i64()] {
        let bad = call(Some(wrong));
        assert_eq!(
            bad.stats.allocations, 0,
            "bad destination detected too late"
        );
        rejects(bad, FailureKind::InvalidMir, "result slot expects");
    }
    for dest in [None, Some(MirType::Class(cursor))] {
        let result = call(dest);
        assert_eq!(result.status, Ok(0));
        assert_eq!(result.stats.allocations, 1);
    }
}

/// The interpreter asks the verifier's question about a call result. Its own
/// narrower copy called the first module invalid. The verifier wants a new
/// closure promoted before it is shareable, and the interpreter cannot promote,
/// so the module is built by hand. The second module reaches a trap whose text
/// comes from the table that native programs use. The third stores a plain
/// closure in a shareable slot, which stays an error.
#[test]
fn a_shareable_closure_is_returned_into_a_plain_closure_slot() {
    let closure = |is_send| MirType::Closure {
        abi: ClosureAbi::Direct,
        params: vec![MirType::i64()],
        ret: Box::new(MirType::i64()),
        is_send,
    };
    let build = |expected: i128, made: bool, slot: bool| {
        let mut m = MirModule::new("plain_slot");
        let params = vec![(None, MirType::RawPtr, S), (None, MirType::i64(), S)];
        let mut step =
            MirBuilder::new_function(m.next_func_id(), "step", params, MirType::i64(), S);
        step.func_mut().is_cancellable = false;
        let n = step.func().params[1];
        step.assign(RETURN, Rvalue::Use(Operand::copy_local(n)), S);
        step.ret(S);
        let func = m.add_function(step.finish());

        let mut make = MirBuilder::new_function(m.next_func_id(), "make", vec![], closure(made), S);
        make.func_mut().is_cancellable = false;
        let captures = vec![];
        make.assign(RETURN, Rvalue::AllocClosure { func, captures }, S);
        make.ret(S);
        let make = m.add_function(make.finish());

        let mut b = start();
        b.func_mut().is_cancellable = false;
        let plain = b.new_temp(closure(slot), None, S);
        let result = b.new_temp(MirType::i64(), None, S);
        let (made, called, good, bad) =
            (b.new_block(), b.new_block(), b.new_block(), b.new_block());
        let slot = Some(Place::local(plain));
        b.call(
            MirCallee::Direct(make),
            vec![],
            slot,
            made,
            None,
            None,
            false,
            S,
        );
        b.switch_to_block(made);
        b.call(
            MirCallee::Closure(Place::local(plain)),
            vec![Operand::const_i64(41)],
            Some(Place::local(result)),
            called,
            None,
            None,
            false,
            S,
        );
        b.switch_to_block(called);
        b.rc_dec(plain, false, S);
        b.switch_int(Operand::copy_local(result), vec![(expected, good)], bad, S);
        b.switch_to_block(bad);
        b.trap(TrapReason::Unreachable, S);
        b.switch_to_block(good);
        b.ret(S);
        m.entry_fn = Some(m.add_function(b.finish()));
        m
    };
    assert!(finch_mir::compatible_value(&closure(false), &closure(true)));
    assert!(!finch_mir::compatible_value(
        &closure(true),
        &closure(false)
    ));
    let run = |module| run(&module, &Options::default());
    assert_eq!(run(build(41, true, false)).status, Ok(0));
    rejects(
        run(build(40, true, false)),
        FailureKind::Trap,
        traps::message(traps::UNREACHABLE),
    );
    rejects(
        run(build(41, false, true)),
        FailureKind::InvalidMir,
        "result slot expects",
    );
}

#[test]
fn endian_builtins_check_buffer_and_word_types_even_for_empty_inputs() {
    for (elem, word, reason) in [
        (MirType::i64(), MirConst::u64(1), "expected ["),
        (MirType::u8(), MirConst::i64(1), "expected UInt"),
    ] {
        let mut b = start();
        let ok = b.new_block();
        b.call(
            MirCallee::Builtin(BuiltinId::rt_endian_write_u16),
            vec![
                Operand::Const(MirConst::EmptyBuffer(MirType::array(elem))),
                Operand::const_i64(0),
                Operand::Const(word),
                Operand::const_bool(false),
            ],
            None,
            ok,
            None,
            None,
            false,
            S,
        );
        b.switch_to_block(ok);
        rejects(execute(b), FailureKind::InvalidMir, reason);
    }
}

#[test]
fn discarded_optional_write_releases_its_payload_and_borrows_its_input() {
    let mut b = start();
    let bytes = b.new_temp(MirType::array(MirType::u8()), None, S);
    let write = b.new_block();
    let done = b.new_block();
    let word = Operand::Const(MirConst::u64(42));
    let order = Operand::const_bool(true);
    b.call(
        MirCallee::Builtin(BuiltinId::rt_endian_append_u16),
        vec![
            Operand::Const(MirConst::EmptyBuffer(MirType::array(MirType::u8()))),
            word.clone(),
            order.clone(),
        ],
        Some(bytes.into()),
        write,
        None,
        None,
        false,
        S,
    );
    b.switch_to_block(write);
    b.call(
        MirCallee::Builtin(BuiltinId::rt_endian_write_u16),
        vec![
            Operand::copy_local(bytes),
            Operand::const_i64(0),
            word,
            order,
        ],
        None,
        done,
        None,
        None,
        false,
        S,
    );
    b.switch_to_block(done);
    b.rc_dec(bytes, false, S);
    let execution = execute(b);
    assert_eq!(execution.status, Ok(0));
    assert_eq!(execution.stats.allocations, 2);
}

#[test]
fn rejects_reads_from_each_non_live_state() {
    for reason in ["uninitialized", "moved", "dead", "released"] {
        let mut b = start();
        let x = b.new_temp(MirType::String, None, S);
        let y = b.new_temp(MirType::String, None, S);
        if reason != "uninitialized" {
            b.assign(x, Rvalue::Use(Operand::const_str("one")), S);
            match reason {
                "moved" => b.assign(y, Rvalue::Use(Operand::move_local(x)), S),
                "released" => b.rc_dec(x, false, S),
                _ => {
                    b.rc_dec(x, false, S);
                    b.storage_dead(x, S);
                }
            }
        }
        b.rc_dec(x, false, S);
        rejects(
            execute(b),
            FailureKind::InvalidMir,
            &format!("read of {reason} local"),
        );
    }
}

#[test]
fn checks_real_claims_even_when_the_slots_look_balanced() {
    for retains in 0..=2 {
        let mut b = start();
        // Nobody counts a constant, so make the list here.
        let list = MirType::Array(Box::new(MirType::i64()));
        let x = b.new_temp(list.clone(), None, S);
        let y = b.new_temp(list, None, S);
        let made = Rvalue::Aggregate {
            kind: AggregateKind::Array(MirType::i64()),
            operands: vec![Operand::const_i64(1)],
        };
        b.assign(x, made, S);
        for _ in 0..retains {
            b.rc_inc(x, S);
        }
        b.assign(y, Rvalue::Use(Operand::copy_local(x)), S);
        b.rc_dec(x, false, S);
        b.rc_dec(y, false, S);
        match retains {
            0 => rejects(execute(b), FailureKind::InvalidMir, "release of allocation"),
            1 => assert_eq!(execute(b).status, Ok(0)),
            _ => rejects(execute(b), FailureKind::InvalidMir, "leaked"),
        }
    }
}

#[test]
fn live_references_may_not_be_lost_on_assignment_or_return() {
    for overwrite in [true, false] {
        let mut b = start();
        let x = b.new_temp(MirType::String, None, S);
        b.assign(x, Rvalue::Use(Operand::const_str("owned")), S);
        if overwrite {
            b.assign(x, Rvalue::Use(Operand::const_str("lost")), S);
        }
        rejects(
            execute(b),
            FailureKind::InvalidMir,
            if overwrite {
                "overwriting"
            } else {
                "live reference"
            },
        );
    }
}

#[test]
fn reading_an_inactive_but_well_typed_payload_fails() {
    let mut module = MirModule::new("optional");
    let option = module.add_enum(
        "Maybe",
        vec![
            EnumVariantDef::new(0, "none", vec![]),
            EnumVariantDef::new(1, "some", vec![MirType::i64()]),
        ],
        true,
        false,
        false,
        S,
    );
    let mut b = start();
    let x = b.new_temp(MirType::Enum(option), None, S);
    let y = b.new_temp(MirType::i64(), None, S);
    b.assign(
        x,
        Rvalue::Aggregate {
            kind: AggregateKind::Enum {
                enum_id: option,
                tag: 0,
            },
            operands: vec![],
        },
        S,
    );
    b.assign(
        y,
        Rvalue::Use(Operand::Copy(Place::local(x).variant_payload(1, 0))),
        S,
    );
    b.ret(S);
    rejects(
        enter(module, b, Options::default()),
        FailureKind::InvalidMir,
        "inactive variant",
    );
}

/// The module records which handle is the scope of a task. A handle that is
/// only named `Scope` holds no scope.
#[test]
fn only_the_recorded_scope_handle_holds_a_scope() {
    use finch_abi::symbols::{RT_SCOPE_BEGIN, RT_SCOPE_DRAIN, RT_SCOPE_END};

    for recorded in [true, false] {
        let mut m = MirModule::new("scope");
        let handle = m.add_opaque("Scope", false, false, false, false, false);
        m.scope_handle = recorded.then_some(handle);
        let mut b = start();
        let scope = b.new_temp(MirType::OpaqueHandle(handle), None, S);
        let null = Operand::Const(MirConst::NullPtr);
        let calls = [
            (RT_SCOPE_BEGIN, null, Some(Place::local(scope))),
            (RT_SCOPE_DRAIN, Operand::copy_local(scope), None),
            (RT_SCOPE_END, Operand::copy_local(scope), None),
        ];
        for (name, arg, dest) in calls {
            let next = b.new_block();
            let callee = MirCallee::runtime(name);
            b.call(callee, vec![arg], dest, next, None, None, false, S);
            b.switch_to_block(next);
        }
        b.ret(S);
        let execution = enter(m, b, Options::default());
        if recorded {
            assert_eq!(execution.status, Ok(0));
        } else {
            rejects(
                execution,
                FailureKind::InvalidMir,
                "expected Scope, got Scope(",
            );
        }
    }
}

#[test]
fn error_and_cancellation_take_their_own_edges_without_setting_the_result() {
    for (path, expected) in [(0, 7), (1, 11), (2, 13)] {
        let mut m = MirModule::new("status");
        let mut child =
            MirBuilder::new_function(m.next_func_id(), "child", vec![], MirType::i64(), S);
        child.func_mut().error_ty = Some(MirType::i64());
        match path {
            1 => child.propagate_error(Some(Operand::const_i64(3)), S),
            2 => child.propagate_cancel(S),
            _ => {
                child.assign(RETURN, Rvalue::Use(Operand::const_i64(7)), S);
                child.ret(S);
            }
        }
        let callee = m.add_function(child.finish());
        let mut b = MirBuilder::new_function(m.next_func_id(), "main", vec![], MirType::i64(), S);
        let ok = b.new_block();
        let err = b.new_block();
        let cancel = b.new_block();
        b.call(
            MirCallee::Direct(callee),
            vec![],
            Some(RETURN.into()),
            ok,
            Some(err),
            Some(cancel),
            false,
            S,
        );
        b.switch_to_block(ok);
        b.ret(S);
        for (bb, n) in [(err, 11), (cancel, 13)] {
            b.switch_to_block(bb);
            b.assign(RETURN, Rvalue::Use(Operand::const_i64(n)), S);
            b.ret(S);
        }
        assert_eq!(enter(m, b, Options::default()).status, Ok(expected));
    }
}

#[test]
fn bounds_work_and_trace_independently() {
    let mut b = start();
    b.goto(BlockId::ENTRY, S);
    let result = enter(
        MirModule::new("forever"),
        b,
        Options {
            max_steps: 99,
            trace_depth: 3,
            ..Options::default()
        },
    );
    assert_eq!(result.stats.steps, 99);
    assert_eq!(result.trace.len(), 3);
    assert!(result.trace[0].starts_with("97 "));
    rejects(result, FailureKind::Limit, "step limit");
}

#[test]
fn recursive_calls_exhaust_finch_frames_without_recursing_in_rust() {
    let mut b = start();
    let ok = b.new_block();
    b.call(
        MirCallee::Direct(FuncId::new(0)),
        vec![],
        None,
        ok,
        None,
        None,
        false,
        S,
    );
    b.switch_to_block(ok);
    b.ret(S);
    let result = enter(
        MirModule::new("recurse"),
        b,
        Options {
            max_frames: 200,
            ..Options::default()
        },
    );
    assert_eq!(result.stats.max_depth, 200);
    assert_eq!(result.status.as_ref().unwrap_err().stack.len(), 32);
    rejects(result, FailureKind::Limit, "call depth");
}

#[test]
fn foreign_and_unknown_runtime_calls_never_escape_to_native_code() {
    for callee in [
        MirCallee::Foreign("unavailable".into()),
        MirCallee::Runtime("rt_unknown".into()),
    ] {
        let mut b = start();
        let ok = b.new_block();
        b.call(callee, vec![], None, ok, None, None, false, S);
        b.switch_to_block(ok);
        rejects(execute(b), FailureKind::Unsupported, "call");
    }
}
