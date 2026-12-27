//! Verify hand-built closures even when an alias crosses a helper call.
#![allow(clippy::expect_used)]

use finch_diagnostics::{FileId, Span};
use finch_mir::{
    AggregateKind, LocalId, MirBuilder, MirCallee, MirModule, MirType, Operand, Place, Rvalue,
    Statement, StatementKind, VerifyErrorKind, verify_module,
};

const S: Span = Span::DUMMY;
const ALLOC: Span = Span::from_offsets(FileId::new(0), 10, 20);
const ALIAS: Span = Span::from_offsets(FileId::new(0), 5, 9);
const FORWARD: Span = Span::from_offsets(FileId::new(0), 21, 30);
const CALL: Span = Span::from_offsets(FileId::new(0), 40, 43);

fn closure(ret: MirType) -> MirType {
    MirType::Closure {
        params: vec![],
        ret: Box::new(ret),
        is_send: false,
    }
}

fn callback() -> MirType {
    closure(MirType::Void)
}

fn forwarded(err: bool, cancel: bool) -> MirModule {
    let mut m = MirModule::new("closures");
    let mut entry = MirBuilder::new_function(
        m.next_func_id(),
        "entry",
        vec![(None, MirType::RawPtr, S)],
        MirType::Void,
        S,
    );
    entry.func_mut().is_cancellable = true;
    entry.ret(S);
    let func = m.add_function(entry.finish());

    let ty = callback();
    let mut helper = MirBuilder::new_function(
        m.next_func_id(),
        "helper",
        vec![(None, ty.clone(), S)],
        MirType::Void,
        S,
    );
    let param = helper.func().params[0];
    let done = helper.new_block();
    helper.call(
        MirCallee::Closure(Place::local(param)),
        vec![],
        None,
        done,
        err.then_some(done),
        cancel.then_some(done),
        false,
        CALL,
    );
    helper.switch_to_block(done);
    helper.rc_dec(param, false, S);
    helper.ret(S);
    let helper = m.add_function(helper.finish());

    let mut owner = MirBuilder::new_function(m.next_func_id(), "owner", vec![], MirType::Void, S);
    let work = owner.new_temp(ty.clone(), None, S);
    let alias = owner.new_temp(ty, None, S);
    owner.assign(
        work,
        Rvalue::AllocClosure {
            func,
            captures: vec![],
        },
        ALLOC,
    );
    owner.assign(alias, Rvalue::Use(Operand::move_local(work)), ALIAS);
    let done = owner.new_block();
    owner.call(
        MirCallee::Direct(helper),
        vec![Operand::move_local(alias)],
        None,
        done,
        None,
        None,
        false,
        FORWARD,
    );
    owner.switch_to_block(done);
    owner.ret(S);
    m.add_function(owner.finish());
    m
}

fn rejected(m: &MirModule, location: Span, reason: &str) {
    let errors = verify_module(m).expect_err("incompatible closure ABI");
    assert!(
        errors.iter().any(|e| e.span == location
            && matches!(
                &e.kind, VerifyErrorKind::InvalidStructure(msg) if msg.contains(reason)
            )),
        "{errors:?}"
    );
}

#[test]
fn indirect_calls_must_match_the_hidden_outcome_parameter() {
    for (err, cancel) in [(false, true), (true, true), (true, false)] {
        verify_module(&forwarded(err, cancel)).expect("matching entry and call");
    }
    rejected(
        &forwarded(false, false),
        CALL,
        "a closure call needs an error or cancellation edge",
    );
}

#[test]
fn allocation_copy_and_forwarding_cannot_change_the_closure_signature() {
    let original = forwarded(false, true);
    // The caller always passes an outcome record without space for an error.
    let mut m = original.clone();
    m.functions[0].is_cancellable = false;
    rejected(&m, ALLOC, "calling convention");
    m.functions[0].error_ty = Some(MirType::i64());
    rejected(&m, ALLOC, "error payload");
    m.functions[0].is_cancellable = true;
    rejected(&m, ALLOC, "error payload");

    let mut m = original.clone();
    m.functions[1].locals[1].ty = closure(MirType::i64());
    rejected(&m, FORWARD, "incompatible signature");

    let mut m = original;
    m.functions[2].locals[2].ty = closure(MirType::i64());
    rejected(&m, ALIAS, "incompatible signature");
}

#[test]
fn projected_closures_preserve_the_signature_at_spawn() {
    let mut m = MirModule::new("spawn");
    let ty = callback();
    let mut b = MirBuilder::new_function(
        m.next_func_id(),
        "spawn",
        vec![(None, ty.clone(), S)],
        MirType::Void,
        S,
    );
    let param = b.func().params[0];
    let tuple = b.new_temp(MirType::Tuple(vec![ty]), None, S);
    b.assign(
        tuple,
        Rvalue::Aggregate {
            kind: AggregateKind::Tuple,
            operands: vec![Operand::move_local(param)],
        },
        ALIAS,
    );
    let done = b.new_block();
    let cancelled = b.new_block();
    b.flush_suspects(S);
    b.make_shared(Place::local(tuple).field(0), S);
    b.call(
        MirCallee::runtime(finch_abi::symbols::RT_SCOPE_SPAWN),
        vec![
            Operand::Const(finch_mir::MirConst::NullPtr),
            Operand::Copy(Place::local(tuple).field(0)),
        ],
        None,
        done,
        None,
        Some(cancelled),
        false,
        CALL,
    );
    b.switch_to_block(cancelled);
    b.rc_dec(tuple, false, S);
    b.propagate_cancel(S);
    b.switch_to_block(done);
    b.rc_dec(tuple, false, S);
    b.ret(S);
    let id = m.add_function(b.finish());
    verify_module(&m).expect("cancellable callback");
    for edge in [None, Some(done)] {
        let mut invalid = m.clone();
        let entry = invalid.functions[id.index()].blocks[0]
            .terminator
            .as_mut()
            .expect("spawn");
        if let finch_mir::TerminatorKind::Call { cancel, .. } = &mut entry.kind {
            *cancel = edge;
        }
        rejected(
            &invalid,
            CALL,
            "rt_scope_spawn requires a cancellation edge",
        );
    }
    let other = closure(MirType::i64());
    m.functions[id.index()].locals[tuple.index()].ty = MirType::Tuple(vec![other]);
    rejected(&m, ALIAS, "incompatible signature");
}

#[test]
fn error_writes_match_the_space_declared_by_the_entry() {
    let mut m = MirModule::new("error");
    let mut b = MirBuilder::new_function(m.next_func_id(), "fail", vec![], MirType::Void, S);
    b.func_mut().error_ty = Some(MirType::i64());
    b.propagate_error(Some(Operand::const_i64(5)), CALL);
    let id = m.add_function(b.finish());
    verify_module(&m).expect("matching error payload");
    m.functions[id.index()].error_ty = None;
    rejected(&m, CALL, "error payload");
}

/// The `& Send` type promises atomic counts for the whole environment. A
/// plain closure earns it right after `MakeShared` and in no other way.
#[test]
fn a_closure_becomes_sendable_only_after_promotion() {
    let sendable = |ty: MirType| match ty {
        MirType::Closure { params, ret, .. } => MirType::Closure {
            params,
            ret,
            is_send: true,
        },
        other => other,
    };
    let original = forwarded(false, true);

    // The helper takes the plain type, so the alias also drops the promise.
    let mut promoted = original.clone();
    let owner = &mut promoted.functions[2];
    owner.locals[2].ty = sendable(callback());
    let share = Statement {
        kind: StatementKind::MakeShared(Place::local(LocalId::new(1))),
        span: ALIAS,
    };
    owner.blocks[0].statements.insert(1, share);
    verify_module(&promoted).expect("promoted before the conversion");

    let mut unshared = original.clone();
    unshared.functions[2].locals[2].ty = sendable(callback());
    rejected(&unshared, ALIAS, "incompatible signature");

    let mut allocated = original;
    allocated.functions[2].locals[1].ty = sendable(callback());
    rejected(&allocated, ALLOC, "promoted");
}
