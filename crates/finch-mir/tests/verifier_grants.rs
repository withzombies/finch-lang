//! A committed grant needs its own cleanup before a poll, a parking call or an exit.
#![allow(clippy::expect_used)]

use finch_abi::symbols;
use finch_diagnostics::{FileId, Span};
use finch_mir::{
    BlockId, ClassId, ExitActionId, FuncId, LocalId, MirBuilder, MirCallee, MirModule, MirType,
    Operand, Place, Rvalue, ScopeId, Statement, StatementKind, VerifyErrorKind, verify_function,
};

const HERE: Span = Span::from_offsets(FileId::new(0), 10, 14);
const RECEIVER: LocalId = LocalId::new(1);
const OTHER: LocalId = LocalId::new(2);
const BRANCH: LocalId = LocalId::new(3);

fn builder() -> MirBuilder {
    MirBuilder::new_function(
        FuncId::new(0),
        "grant",
        vec![
            (None, MirType::Class(ClassId::new(0)), HERE),
            (None, MirType::Class(ClassId::new(0)), HERE),
            (None, MirType::Bool, HERE),
        ],
        MirType::Void,
        HERE,
    )
}

fn action(b: &mut MirBuilder, resource: Option<LocalId>) -> ExitActionId {
    let scope = b.push_scope(HERE);
    let id = b.func_mut().add_exit_action(scope, resource, HERE);
    b.pop_scope();
    id
}

// A nonparking call keeps the adoption rule independent of the parking rule.
fn acquire(b: &mut MirBuilder, result: LocalId, ok: BlockId) {
    b.call(
        MirCallee::foreign("acquire"),
        vec![],
        Some(Place::local(result)),
        ok,
        None,
        None,
        true,
        HERE,
    );
}

/// The objects of the parameters are released on the way out, as in lowered
/// code.
fn check(b: MirBuilder, expected: Option<(BlockId, Option<usize>, VerifyErrorKind)>) {
    let mut func = b.finish();
    for block in &mut func.blocks {
        let exit = block.terminator.as_ref().map(|exit| &exit.kind);
        if !exit.is_some_and(|exit| exit.successors().is_empty()) {
            continue;
        }
        for object in [RECEIVER, OTHER] {
            let place = Place::local(object);
            let release = StatementKind::RcDec {
                place,
                cyclic: false,
            };
            block.statements.push(Statement::new(release, HERE));
        }
    }
    let result = verify_function(&MirModule::default(), &func);
    if let Some(expected) = expected {
        let errors = result.expect_err("malformed grant handoff");
        assert_eq!(errors.len(), 1, "{errors:?}");
        let e = &errors[0];
        assert_eq!((e.block, e.stmt_index, e.kind.clone()), expected);
        assert_eq!(e.span, HERE);
    } else {
        result.expect("valid grant handoff");
    }
}

fn pending(grant_block: BlockId) -> VerifyErrorKind {
    VerifyErrorKind::PollBeforeArmingGrant { grant_block }
}

#[test]
fn a_different_resource_cannot_cover_the_poll() {
    for unrelated in [None, Some(OTHER)] {
        for late in [false, true] {
            let mut b = builder();
            let slot = b.new_temp(MirType::i64(), None, HERE);
            let handoff = b.new_block();
            let correct = action(&mut b, Some(slot));
            let other = action(&mut b, unrelated);
            acquire(&mut b, slot, handoff);
            b.switch_to_block(handoff);
            b.arm_exit_action(other, HERE);
            if late {
                b.poll_check(HERE);
            }
            b.arm_exit_action(correct, HERE);
            b.poll_check(HERE);
            b.consume_exit_action(correct, HERE);
            b.consume_exit_action(other, HERE);
            b.ret(HERE);
            check(
                b,
                late.then_some((handoff, Some(1), pending(BlockId::ENTRY))),
            );
        }
    }
}

fn enter(b: &mut MirBuilder, resource: LocalId) -> (ExitActionId, BlockId, BlockId) {
    let guard = b
        .func_mut()
        .add_exit_action(ScopeId::ROOT, Some(resource), HERE);
    b.func_mut().actor_guard = Some(guard);
    let granted = b.new_block();
    let denied = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_ACTOR_ENTER),
        vec![Operand::copy_local(RECEIVER)],
        None,
        granted,
        None,
        Some(denied),
        true,
        HERE,
    );
    (guard, granted, denied)
}

#[test]
fn the_actor_guard_must_release_the_receiver_that_entered() {
    for (resource, different_guard) in [(RECEIVER, false), (RECEIVER, true), (OTHER, false)] {
        let mut b = builder();
        let (guard, handoff, denied) = enter(&mut b, resource);
        let armed = if different_guard {
            action(&mut b, Some(resource))
        } else {
            guard
        };
        b.switch_to_block(denied);
        b.propagate_cancel(HERE);
        b.switch_to_block(handoff);
        b.arm_exit_action(armed, HERE);
        b.consume_exit_action(armed, HERE);
        b.ret(HERE);
        check(
            b,
            (different_guard || resource != RECEIVER).then_some((
                handoff,
                None,
                pending(BlockId::ENTRY),
            )),
        );
    }
}

#[test]
fn a_second_acquisition_does_not_discard_a_pending_grant() {
    for both in [true, false] {
        let mut b = builder();
        let first = b.new_temp(MirType::i64(), None, HERE);
        let second = b.new_temp(MirType::i64(), None, HERE);
        let next = b.new_block();
        let done = b.new_block();
        let a = action(&mut b, Some(first));
        let z = action(&mut b, Some(second));
        acquire(&mut b, first, next);
        b.switch_to_block(next);
        acquire(&mut b, second, done);
        b.switch_to_block(done);
        b.arm_exit_action(z, HERE);
        b.consume_exit_action(z, HERE);
        if both {
            b.arm_exit_action(a, HERE);
            b.consume_exit_action(a, HERE);
        }
        b.ret(HERE);
        check(b, (!both).then_some((done, None, pending(BlockId::ENTRY))));
    }
}

#[test]
fn a_shared_cleanup_must_cover_every_incoming_acquisition() {
    for same in [true, false] {
        let mut b = builder();
        let first = b.new_temp(MirType::i64(), None, HERE);
        let second = b.new_temp(MirType::i64(), None, HERE);
        // Keep the first slot live on both paths to isolate the grant check.
        b.assign(first, Rvalue::Use(Operand::const_i64(0)), HERE);
        let a = b.new_block();
        let z = b.new_block();
        let done = b.new_block();
        let guard = action(&mut b, Some(first));
        b.switch_int(Operand::copy_local(BRANCH), vec![(0, a)], z, HERE);
        b.switch_to_block(a);
        acquire(&mut b, first, done);
        b.switch_to_block(z);
        acquire(&mut b, if same { first } else { second }, done);
        b.switch_to_block(done);
        b.arm_exit_action(guard, HERE);
        b.consume_exit_action(guard, HERE);
        b.propagate_error(None, HERE);
        check(b, (!same).then_some((done, None, pending(z))));
    }
}

#[test]
fn reacquiring_into_the_same_slot_loses_the_first_value() {
    let mut b = builder();
    let slot = b.new_temp(MirType::i64(), None, HERE);
    let next = b.new_block();
    let done = b.new_block();
    let guard = action(&mut b, Some(slot));
    acquire(&mut b, slot, next);
    b.switch_to_block(next);
    acquire(&mut b, slot, done);
    b.switch_to_block(done);
    b.arm_exit_action(guard, HERE);
    b.consume_exit_action(guard, HERE);
    b.propagate_cancel(HERE);
    check(b, Some((done, None, pending(BlockId::ENTRY))));
}

#[test]
fn the_cleanup_cannot_read_an_uninitialized_error_edge_result() {
    for ty in [MirType::i64(), MirType::Void] {
        let mut b = builder();
        let slot = b.new_temp(ty, None, HERE);
        let guard = action(&mut b, Some(slot));
        let done = b.new_block();
        b.call(
            MirCallee::foreign("acquire"),
            vec![],
            Some(slot.into()),
            done,
            Some(done),
            None,
            true,
            HERE,
        );
        b.switch_to_block(done);
        b.arm_exit_action(guard, HERE);
        b.consume_exit_action(guard, HERE);
        b.ret(HERE);
        check(
            b,
            Some((
                done,
                Some(0),
                VerifyErrorKind::UninitializedRead { local: slot },
            )),
        );
    }
}

#[test]
fn ordinary_writes_cannot_substitute_a_new_resource() {
    for replace in [false, true] {
        let mut b = builder();
        let slot = b.new_temp(MirType::i64(), None, HERE);
        let other = b.new_temp(MirType::i64(), None, HERE);
        let guard = action(&mut b, Some(slot));
        let done = b.new_block();
        acquire(&mut b, slot, done);
        b.switch_to_block(done);
        b.assign(
            if replace { slot } else { other },
            Rvalue::Use(Operand::const_i64(0)),
            HERE,
        );
        b.arm_exit_action(guard, HERE);
        b.consume_exit_action(guard, HERE);
        b.ret(HERE);
        check(b, replace.then_some((done, None, pending(BlockId::ENTRY))));
    }
}

#[test]
fn the_adopted_local_must_exist() {
    let mut b = builder();
    let bad = LocalId::new(99);
    let guard = action(&mut b, Some(bad));
    b.arm_exit_action(guard, HERE);
    b.consume_exit_action(guard, HERE);
    b.ret(HERE);
    check(
        b,
        Some((
            BlockId::ENTRY,
            None,
            VerifyErrorKind::InvalidStructure(format!(
                "exit action {guard} refers to out-of-bounds local {bad}"
            )),
        )),
    );
}

#[test]
fn a_failed_acquisition_owes_nothing_and_a_success_cannot_wait() {
    for (symbol, cancellable, blocks) in [
        (symbols::RT_MUTEX_LOCK, false, true),
        (symbols::RT_SEMAPHORE_TRY_ACQUIRE, true, true),
        (symbols::RT_SEMAPHORE_TRY_ACQUIRE, false, false),
    ] {
        let mut b = builder();
        let slot = b.new_temp(MirType::Void, None, HERE);
        let guard = action(&mut b, Some(slot));
        let unrelated = action(&mut b, None);
        let granted = b.new_block();
        let denied = b.new_block();
        let cancelled = b.new_block();
        let done = b.new_block();
        b.call(
            MirCallee::foreign("acquire"),
            vec![],
            Some(slot.into()),
            granted,
            Some(denied),
            Some(cancelled),
            true,
            HERE,
        );
        b.switch_to_block(denied);
        b.propagate_error(None, HERE);
        b.switch_to_block(cancelled);
        b.propagate_cancel(HERE);
        b.switch_to_block(granted);
        b.arm_exit_action(unrelated, HERE);
        b.call(
            MirCallee::runtime(symbol),
            vec![Operand::copy_local(RECEIVER)],
            None,
            done,
            None,
            cancellable.then_some(done),
            false,
            HERE,
        );
        b.switch_to_block(done);
        b.arm_exit_action(guard, HERE);
        b.consume_exit_action(guard, HERE);
        b.consume_exit_action(unrelated, HERE);
        b.ret(HERE);
        check(
            b,
            blocks.then_some((granted, None, pending(BlockId::ENTRY))),
        );
    }
}

#[test]
fn a_denied_turn_cannot_arm_an_actor_release() {
    for merged in [false, true] {
        let mut b = builder();
        let (guard, granted, denied) = enter(&mut b, RECEIVER);
        b.switch_to_block(denied);
        if merged {
            b.goto(granted, HERE);
        } else {
            b.arm_exit_action(guard, HERE);
            b.consume_exit_action(guard, HERE);
            b.propagate_cancel(HERE);
        }
        b.switch_to_block(granted);
        b.arm_exit_action(guard, HERE);
        b.consume_exit_action(guard, HERE);
        b.ret(HERE);
        check(
            b,
            Some((
                if merged { granted } else { denied },
                Some(0),
                VerifyErrorKind::InvalidStructure(
                    "actor cleanup requires a granted turn on every incoming path".into(),
                ),
            )),
        );
    }
}
