//! Exercise the verifier directly, including metadata that is absent from
//! the ordinary operand lists.
#![allow(clippy::expect_used)]

use finch_abi::{builtins::BuiltinId, symbols};
use finch_diagnostics::{FileId, Span};
use finch_mir::{
    BlockId, ClassId, FuncId, HandoffArg, HandoffMeta, HandoffMode, LocalId, LocalKind, MirBuilder,
    MirCallee, MirModule, MirType, Operand, Place, Rvalue, ScopeId, VerifyErrorKind,
    verify_function,
};

const HERE: Span = Span::from_offsets(FileId::new(0), 5, 12);
const INPUT: LocalId = LocalId::new(1);

fn builder(params: Vec<MirType>) -> MirBuilder {
    let params = params.into_iter().map(|ty| (None, ty, HERE)).collect();
    MirBuilder::new_function(FuncId::new(0), "verify", params, MirType::Void, HERE)
}

#[test]
fn a_builtin_can_block_before_cleanup_even_without_a_cancel_edge() {
    use BuiltinId::*;
    let handle = Operand::const_i64(1);
    for (id, args, blocks) in [
        (rt_term_detect, vec![Operand::const_bool(false)], true),
        (rt_process_wait, vec![handle.clone()], true),
        (rt_fs_output_finish, vec![handle.clone()], true),
        (
            rt_dns_lookup,
            vec![Operand::const_str("localhost"), handle.clone()],
            true,
        ),
        (rt_task_key, vec![], false),
        (rt_term_escape, vec![Operand::const_str("hello")], false),
        (rt_fs_output_abandon, vec![handle], false),
    ] {
        for armed in [false, true] {
            let mut b = builder(vec![MirType::Class(ClassId::new(0))]);
            b.func_mut().locals[INPUT.index()].is_borrowed = true;
            let cleanup = b.func_mut().add_exit_action(ScopeId::ROOT, None, HERE);
            let call = b.new_block();
            let done = b.new_block();
            b.call(
                MirCallee::runtime(symbols::RT_SEMAPHORE_ACQUIRE),
                vec![Operand::copy_local(INPUT)],
                None,
                call,
                None,
                None,
                true,
                HERE,
            );
            b.switch_to_block(call);
            if armed {
                b.arm_exit_action(cleanup, HERE);
            }
            b.call(
                MirCallee::Builtin(id),
                args.clone(),
                None,
                done,
                None,
                None,
                false,
                HERE,
            );
            b.switch_to_block(done);
            if !armed {
                b.arm_exit_action(cleanup, HERE);
            }
            b.consume_exit_action(cleanup, HERE);
            b.ret(HERE);

            let result = verify_function(&MirModule::default(), &b.finish());
            if blocks && !armed {
                let errors = result.expect_err("wait before cleanup is armed");
                assert_eq!(errors.len(), 1, "{id:?}");
                assert_eq!(
                    errors[0].kind,
                    VerifyErrorKind::PollBeforeArmingGrant {
                        grant_block: BlockId::ENTRY
                    }
                );
                assert_eq!((errors[0].block, errors[0].span), (call, HERE));
            } else {
                assert!(result.is_ok(), "{id:?}, armed={armed}: {result:?}");
            }
        }
    }
}

#[test]
fn malformed_drop_flag_is_a_located_error() {
    let mut b = builder(vec![]);
    let flag = b.new_drop_flag(LocalId::new(99), HERE);
    b.assign(flag, Rvalue::Use(Operand::const_bool(false)), HERE);
    b.ret(HERE);

    let errors = verify_function(&MirModule::default(), &b.finish()).expect_err("invalid flag");
    assert_eq!(errors.len(), 1);
    assert!(matches!(
        errors[0].kind,
        VerifyErrorKind::InvalidStructure(_)
    ));
    assert_eq!(errors[0].span, HERE);
}

#[test]
fn handoff_arguments_and_aliases_must_exist() {
    for (arg_index, aliases) in [(1, vec![]), (0, vec![LocalId::new(99)])] {
        let mut b = builder(vec![]);
        let done = b.new_block();
        b.publish(
            MirCallee::foreign("send"),
            vec![Operand::const_i64(1)],
            None,
            done,
            None,
            None,
            Some(HandoffMeta {
                args: vec![HandoffArg {
                    arg_index,
                    aliases,
                    mode: HandoffMode::Transfer,
                    relies_on_drain: false,
                }],
            }),
            HERE,
        );
        b.switch_to_block(done);
        b.ret(HERE);

        let errors =
            verify_function(&MirModule::default(), &b.finish()).expect_err("invalid metadata");
        assert_eq!(errors.len(), 1);
        assert!(matches!(
            errors[0].kind,
            VerifyErrorKind::InvalidStructure(_)
        ));
        assert_eq!((errors[0].block, errors[0].span), (BlockId::ENTRY, HERE));
    }
}

#[test]
fn indexing_reads_the_index_on_both_sides_of_assignment_and_at_call_destinations() {
    let mut b = builder(vec![MirType::array(MirType::i64())]);
    let index = b.new_temp(MirType::i64(), None, HERE);
    let value = b.new_temp(MirType::i64(), None, HERE);
    let element = Place::local(INPUT).index(index);
    b.assign(element.clone(), Rvalue::Use(Operand::const_i64(5)), HERE);
    b.assign(value, Rvalue::Use(Operand::Copy(element.clone())), HERE);
    let done = b.new_block();
    b.call(
        MirCallee::foreign("next"),
        vec![],
        Some(element),
        done,
        None,
        None,
        false,
        HERE,
    );
    b.switch_to_block(done);
    b.rc_dec(INPUT, false, HERE);
    b.ret(HERE);

    let errors = verify_function(&MirModule::default(), &b.finish()).expect_err("missing index");
    assert_eq!(
        errors.iter().map(|e| e.stmt_index).collect::<Vec<_>>(),
        [Some(0), Some(1), None]
    );
    for error in errors {
        assert_eq!(
            error.kind,
            VerifyErrorKind::UninitializedRead { local: index }
        );
    }
}

#[test]
fn call_initializes_only_the_success_edge_and_consumes_on_all_edges() {
    let mut b = builder(vec![MirType::String]);
    let dest = b.new_temp(MirType::String, None, HERE);
    // Allocate in reverse traversal order to also check diagnostic order.
    let cancel = b.new_block();
    let err = b.new_block();
    let ok = b.new_block();
    b.call(
        MirCallee::foreign("consume"),
        vec![Operand::move_local(INPUT)],
        Some(dest.into()),
        ok,
        Some(err),
        Some(cancel),
        false,
        HERE,
    );
    for block in [ok, err, cancel] {
        b.switch_to_block(block);
        b.rc_dec(dest, false, HERE);
        b.rc_dec(INPUT, false, HERE);
        b.ret(HERE);
    }

    let errors = verify_function(&MirModule::default(), &b.finish()).expect_err("invalid drops");
    let messages: Vec<_> = errors.into_iter().map(|e| (e.block, e.kind)).collect();
    let uninit = VerifyErrorKind::UninitializedRead { local: dest };
    let moved = VerifyErrorKind::PostMoveUse { local: INPUT };
    assert_eq!(
        messages,
        [
            (cancel, uninit.clone()),
            (cancel, moved.clone()),
            (err, uninit),
            (err, moved.clone()),
            (ok, moved),
        ]
    );
}

#[test]
fn backedge_revisits_the_head_and_refines_both_arms_of_a_drop_flag() {
    let mut b = builder(vec![MirType::Bool]);
    let slot = b.new_temp(MirType::String, None, HERE);
    let flag = b.new_drop_flag(slot, HERE);
    let head = b.new_block();
    let release = b.new_block();
    let done = b.new_block();
    b.assign(slot, Rvalue::Use(Operand::const_str("owned")), HERE);
    b.assign(flag, Rvalue::Use(Operand::const_bool(true)), HERE);
    b.goto(head, HERE);
    b.switch_to_block(head);
    b.switch_int(Operand::copy_local(flag), vec![(0, done)], release, HERE);
    b.switch_to_block(release);
    b.rc_dec(slot, false, HERE);
    b.assign(flag, Rvalue::Use(Operand::const_bool(false)), HERE);
    b.goto(head, HERE);
    b.switch_to_block(done);
    b.ret(HERE);
    let mut func = b.finish();
    let module = MirModule::default();
    verify_function(&module, &func).expect("both paths release exactly once");

    // Without resynchronizing, the second trip around the loop can read
    // an uninitialized slot. This requires processing the head again.
    func.blocks[release.index()].statements.pop();
    let errors = verify_function(&module, &func).expect_err("stale drop flag");
    assert!(errors.iter().any(
        |e| e.block == release && e.kind == VerifyErrorKind::UninitializedRead { local: slot }
    ));
}

#[test]
fn an_unresolved_join_cannot_hide_a_live_arc_value() {
    let mut b = builder(vec![]);
    let slot = b.new_temp(MirType::String, None, HERE);
    let flag = b.new_drop_flag(slot, HERE);
    b.func_mut().locals[flag.index()].kind = LocalKind::JoinFlag { tracked: slot };
    let use_result = b.new_block();
    let skip = b.new_block();
    b.assign(
        slot,
        Rvalue::Use(Operand::const_str("previous result")),
        HERE,
    );
    b.assign(flag, Rvalue::Use(Operand::const_bool(false)), HERE);
    b.switch_int(Operand::copy_local(flag), vec![(1, use_result)], skip, HERE);
    b.switch_to_block(use_result);
    b.rc_dec(slot, false, HERE);
    b.ret(HERE);
    b.switch_to_block(skip);
    b.ret(HERE);
    let errors = verify_function(&MirModule::default(), &b.finish())
        .expect_err("unread child still has a prior owned value");
    assert!(
        errors
            .iter()
            .any(|e| e.block == skip && e.kind == VerifyErrorKind::LeakedArcLocal { local: slot })
    );
}

#[test]
fn a_stale_join_flag_cannot_authorize_an_uninitialized_read() {
    for overwrite_flag in [false, true] {
        let mut b = builder(vec![MirType::Bool]);
        let slot = b.new_temp(MirType::Bool, None, HERE);
        let flag = b.new_drop_flag(slot, HERE);
        b.func_mut().locals[flag.index()].kind = LocalKind::JoinFlag { tracked: slot };
        let read = b.new_block();
        let done = b.new_block();
        if overwrite_flag {
            b.assign(flag, Rvalue::Use(Operand::const_bool(false)), HERE);
            b.assign(flag, Rvalue::Use(Operand::copy_local(INPUT)), HERE);
        } else {
            b.assign(slot, Rvalue::Use(Operand::const_bool(true)), HERE);
            b.assign(flag, Rvalue::Use(Operand::const_bool(true)), HERE);
            b.storage_dead(slot, HERE);
        }
        b.switch_int(Operand::copy_local(flag), vec![(0, done)], read, HERE);
        b.switch_to_block(read);
        let observed = b.new_temp(MirType::Bool, None, HERE);
        b.assign(observed, Rvalue::Use(Operand::copy_local(slot)), HERE);
        b.goto(done, HERE);
        b.switch_to_block(done);
        b.ret(HERE);
        let errors =
            verify_function(&MirModule::default(), &b.finish()).expect_err("join flag invalidated");
        assert!(errors.iter().any(
            |e| e.block == read && e.kind == VerifyErrorKind::UninitializedRead { local: slot }
        ));
    }
}

#[test]
fn an_unboxed_value_cannot_initialize_an_existential() {
    let mut b = builder(vec![]);
    let slot = b.new_temp(
        MirType::Existential {
            traits: vec![finch_mir::TraitId::new(1)],
            is_send: false,
        },
        None,
        HERE,
    );
    b.assign(slot, Rvalue::Use(Operand::const_i64(23)), HERE);
    b.ret(HERE);
    let errors = verify_function(&MirModule::default(), &b.finish()).expect_err("unboxed value");
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0].kind, VerifyErrorKind::InvalidStructure(msg) if msg.contains("compatible boxed value"))
    );
    assert_eq!(errors[0].span, HERE);
}

#[test]
fn dynamic_dispatch_checks_receiver_slot_requirement_and_signature() {
    use finch_mir::ir::module::WitnessSignature;
    let bound = finch_mir::TraitId::new(1);
    let mut module = MirModule::default();
    module.witness_signatures.insert(
        bound,
        vec![WitnessSignature {
            requirement: 7,
            params: vec![MirType::i64()],
            ret: MirType::Bool,
        }],
    );
    let erased = MirType::Existential {
        traits: vec![bound],
        is_send: false,
    };
    for (receiver, slot, requirement, argument, result, reason) in [
        (
            MirType::i64(),
            0,
            7,
            Operand::const_i64(1),
            MirType::Bool,
            "receiver",
        ),
        (
            erased.clone(),
            1,
            7,
            Operand::const_i64(1),
            MirType::Bool,
            "out of bounds",
        ),
        (
            erased.clone(),
            0,
            8,
            Operand::const_i64(1),
            MirType::Bool,
            "different requirement",
        ),
        (
            erased.clone(),
            0,
            7,
            Operand::const_bool(false),
            MirType::Bool,
            "argument",
        ),
        (
            erased,
            0,
            7,
            Operand::const_i64(1),
            MirType::i64(),
            "return",
        ),
    ] {
        let mut b = builder(vec![receiver]);
        let out = b.new_temp(result, None, HERE);
        let done = b.new_block();
        b.call(
            MirCallee::DynamicWitness { slot, requirement },
            vec![Operand::copy_local(INPUT), argument],
            Some(Place::local(out)),
            done,
            None,
            None,
            false,
            HERE,
        );
        b.switch_to_block(done);
        b.ret(HERE);
        let errors = verify_function(&module, &b.finish()).expect_err("invalid witness call");
        assert_eq!(errors.len(), 1);
        assert!(
            matches!(&errors[0].kind, VerifyErrorKind::InvalidStructure(msg) if msg.contains(reason)),
            "{reason}: {errors:?}"
        );
        assert_eq!(errors[0].span, HERE);
    }
}
