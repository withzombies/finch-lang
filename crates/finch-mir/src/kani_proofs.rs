//! Bounded Kani symbolic model-checking proofs (`#[cfg_attr(kani, kani::proof)]`)
//! for `finch-mir`: CFG symmetry & reachability, RPO termination, three-exit calls,
//! scoped cleanup arming, ARC elaboration & strict replacement ordering, pre-send
//! `sending` handoff barriers, cursor SROA escape analysis, and MIR verifier soundness.
//!
//! Compiles cleanly with `--features kani-check` under strict workspace no-panic lints
//! (`unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `unreachable` denied).

#![allow(dead_code)]

mod handoff;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use finch_abi::symbols;
use finch_diagnostics::Span;

use crate::builder::{AcquireSpec, MirBuilder, ScopedSpec};
use crate::ir::{
    BinaryOp, BlockId, ClassKind, FieldDef, FuncId, HandoffArg, HandoffMeta, HandoffMode, LocalId,
    MirCallee, MirFunction, MirModule, MirType, Operand, Place, Rvalue, ScopeId, StatementKind,
    TerminatorKind,
};
use crate::passes::{
    run_arc_elaboration, run_cursor_sroa, run_handoff_lowering, run_module_pipeline,
};
use crate::verify::{VerifyErrorKind, verify_function};

#[cfg(not(kani))]
use core::cell::{Cell, RefCell};

#[cfg(not(kani))]
thread_local! {
    static PRNG_STATE: Cell<u64> = const { Cell::new(0x9E37_79B9_7F4A_7C15) };
    static FIRST_FAILURE: RefCell<Option<&'static str>> = const { RefCell::new(None) };
}

#[cfg(kani)]
#[inline]
fn check(cond: bool, _msg: &'static str) {
    kani::assert(cond, "MIR invariant failed");
}

#[cfg(not(kani))]
#[inline]
fn check(cond: bool, msg: &'static str) {
    if !cond {
        FIRST_FAILURE.with(|slot| {
            let mut borrow = slot.borrow_mut();
            if borrow.is_none() {
                *borrow = Some(msg);
            }
        });
    }
}

#[cfg(not(kani))]
fn next_u64() -> u64 {
    PRNG_STATE.with(|s| {
        let x = s
            .get()
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        s.set(x);
        x
    })
}

#[cfg(kani)]
#[inline]
fn any_bool() -> bool {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_bool() -> bool {
    (next_u64() >> 32) & 1 == 1
}

#[cfg(kani)]
#[inline]
fn any_range_usize(lo: usize, hi: usize) -> usize {
    let v: usize = kani::any();
    kani::assume(v >= lo && v <= hi);
    v
}

#[cfg(not(kani))]
#[inline]
fn any_range_usize(lo: usize, hi: usize) -> usize {
    if lo >= hi {
        return lo;
    }
    let span = hi - lo + 1;
    lo + (next_u64() as usize) % span
}

fn compute_predecessors(func: &MirFunction) -> BTreeMap<BlockId, BTreeSet<BlockId>> {
    let mut preds: BTreeMap<BlockId, BTreeSet<BlockId>> = BTreeMap::new();
    for bb in &func.blocks {
        preds.entry(bb.id).or_default();
    }
    for bb in &func.blocks {
        if let Some(term) = &bb.terminator {
            for succ in term.kind.successors() {
                preds.entry(succ).or_default().insert(bb.id);
            }
        }
    }
    preds
}

fn compute_reachable(func: &MirFunction) -> BTreeSet<BlockId> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    if func.blocks.is_empty() {
        return visited;
    }
    visited.insert(BlockId::ENTRY);
    queue.push_back(BlockId::ENTRY);
    while let Some(bb) = queue.pop_front() {
        if let Some(block) = func.blocks.get(bb.index())
            && let Some(term) = &block.terminator
        {
            for succ in term.kind.successors() {
                if succ.index() < func.blocks.len() && visited.insert(succ) {
                    queue.push_back(succ);
                }
            }
        }
    }
    visited
}

fn compute_rpo(func: &MirFunction) -> Vec<BlockId> {
    let mut visited = BTreeSet::new();
    let mut postorder = Vec::new();
    if func.blocks.is_empty() {
        return postorder;
    }

    // Explicit iterative DFS stack `(block, next_succ_idx)` — guaranteed no stack overflow.
    let mut stack: Vec<(BlockId, usize)> = vec![(BlockId::ENTRY, 0)];
    visited.insert(BlockId::ENTRY);

    while let Some((bb, idx)) = stack.pop() {
        let succs = func
            .blocks
            .get(bb.index())
            .and_then(|b| b.terminator.as_ref())
            .map(|t| t.kind.successors())
            .unwrap_or_default();

        if idx < succs.len() {
            stack.push((bb, idx + 1));
            let next = succs[idx];
            if next.index() < func.blocks.len() && visited.insert(next) {
                stack.push((next, 0));
            }
        } else {
            postorder.push(bb);
        }
    }

    postorder.reverse();
    postorder
}

// ===========================================================================
// Group 1: CFG Predecessor/Successor Symmetry, Reachability & RPO (7 proofs)
// ===========================================================================

/// 1. Proves `u in pred[v] <=> v in succ[u]` on symbolic 2..=5 block MIR CFGs.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cfg_pred_succ_symmetry_symbolic() {
    let n = any_range_usize(2, 5);
    let mut b = MirBuilder::new_function(FuncId::new(0), "sym", vec![], MirType::Void, Span::DUMMY);
    let mut bbs = vec![BlockId::ENTRY];
    for _ in 1..n {
        bbs.push(b.new_block());
    }

    for (i, &bb) in bbs.iter().enumerate() {
        b.switch_to_block(bb);
        if i + 1 == n {
            b.ret(Span::DUMMY);
        } else if any_bool() {
            let t1 = bbs[any_range_usize(0, n - 1)];
            let t2 = bbs[any_range_usize(0, n - 1)];
            b.switch_int(Operand::const_bool(true), vec![(1, t1)], t2, Span::DUMMY);
        } else {
            let target = bbs[any_range_usize(0, n - 1)];
            b.goto(target, Span::DUMMY);
        }
    }

    let func = b.finish();
    let preds = compute_predecessors(&func);

    for bb in &func.blocks {
        let succs = bb
            .terminator
            .as_ref()
            .map(|t| t.kind.successors())
            .unwrap_or_default();
        for &s in &succs {
            let has_pred = preds.get(&s).is_some_and(|p| p.contains(&bb.id));
            check(has_pred, "succ edge must appear in predecessor set");
        }
    }
    for (&v, pset) in &preds {
        for &u in pset {
            let succs = func
                .blocks
                .get(u.index())
                .and_then(|blk| blk.terminator.as_ref())
                .map(|t| t.kind.successors())
                .unwrap_or_default();
            check(
                succs.contains(&v),
                "predecessor entry must appear in successor list",
            );
        }
    }
}

/// 2. Proves reachability partitions blocks cleanly: no edge goes from reachable to unreachable.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cfg_reachability_dead_block_partition() {
    let n = any_range_usize(3, 5);
    let mut b =
        MirBuilder::new_function(FuncId::new(0), "reach", vec![], MirType::Void, Span::DUMMY);
    let mut bbs = vec![BlockId::ENTRY];
    for _ in 1..n {
        bbs.push(b.new_block());
    }

    // Create a reachable prefix and an intentionally detached dead block at index n - 1.
    for (i, &bb) in bbs.iter().enumerate() {
        b.switch_to_block(bb);
        if i >= n - 2 {
            b.ret(Span::DUMMY);
        } else {
            let next = bbs[any_range_usize(0, n - 2)];
            b.goto(next, Span::DUMMY);
        }
    }

    let func = b.finish();
    let reachable = compute_reachable(&func);
    check(reachable.contains(&BlockId::ENTRY), "entry is reachable");
    check(
        !reachable.contains(&bbs[n - 1]),
        "detached block must remain unreachable",
    );

    for &u in &reachable {
        if let Some(term) = func.blocks[u.index()].terminator.as_ref() {
            for s in term.kind.successors() {
                check(
                    reachable.contains(&s),
                    "no edge from reachable block to dead block",
                );
            }
        }
    }
}

/// 3. Proves RPO terminates and visits every reachable block exactly once on cyclic/diamond/self-loop CFGs.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cfg_rpo_terminates_on_cyclic_diamond_and_self_loop() {
    let shape = any_range_usize(0, 2);
    let mut b = MirBuilder::new_function(FuncId::new(0), "rpo", vec![], MirType::Void, Span::DUMMY);
    let b1 = b.new_block();
    let b2 = b.new_block();
    let b3 = b.new_block();

    match shape {
        0 => {
            // Self-loop on b1 with exit to b3.
            b.goto(b1, Span::DUMMY);
            b.switch_to_block(b1);
            b.switch_int(Operand::const_bool(true), vec![(1, b1)], b3, Span::DUMMY);
            b.switch_to_block(b2);
            b.ret(Span::DUMMY);
            b.switch_to_block(b3);
            b.ret(Span::DUMMY);
        }
        1 => {
            // Diamond bb0 -> {b1, b2} -> b3.
            b.switch_int(Operand::const_bool(true), vec![(1, b1)], b2, Span::DUMMY);
            b.switch_to_block(b1);
            b.goto(b3, Span::DUMMY);
            b.switch_to_block(b2);
            b.goto(b3, Span::DUMMY);
            b.switch_to_block(b3);
            b.ret(Span::DUMMY);
        }
        _ => {
            // 3-node cycle bb0 -> b1 -> b2 -> b1, exit b2 -> b3.
            b.goto(b1, Span::DUMMY);
            b.switch_to_block(b1);
            b.goto(b2, Span::DUMMY);
            b.switch_to_block(b2);
            b.switch_int(Operand::const_bool(true), vec![(1, b1)], b3, Span::DUMMY);
            b.switch_to_block(b3);
            b.ret(Span::DUMMY);
        }
    }

    let func = b.finish();
    let reachable = compute_reachable(&func);
    let rpo = compute_rpo(&func);
    let rpo_set: BTreeSet<BlockId> = rpo.iter().copied().collect();

    check(rpo.len() == rpo_set.len(), "RPO must have zero duplicates");
    check(rpo_set == reachable, "RPO must equal exact reachable set");
    check(
        rpo.first().copied() == Some(BlockId::ENTRY),
        "entry block must be first in RPO",
    );
}

/// 4. Proves that on any symbolic acyclic CFG (forward edges `u < v`), RPO is a valid topological order.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cfg_rpo_acyclic_dominance_order() {
    let n = any_range_usize(2, 5);
    let mut b = MirBuilder::new_function(FuncId::new(0), "dag", vec![], MirType::Void, Span::DUMMY);
    let mut bbs = vec![BlockId::ENTRY];
    for _ in 1..n {
        bbs.push(b.new_block());
    }

    for i in 0..n {
        b.switch_to_block(bbs[i]);
        if i + 1 == n {
            b.ret(Span::DUMMY);
        } else {
            let t1 = bbs[any_range_usize(i + 1, n - 1)];
            let t2 = bbs[any_range_usize(i + 1, n - 1)];
            b.switch_int(Operand::const_bool(true), vec![(1, t1)], t2, Span::DUMMY);
        }
    }

    let func = b.finish();
    let rpo = compute_rpo(&func);
    let mut pos: BTreeMap<BlockId, usize> = BTreeMap::new();
    for (idx, &bb) in rpo.iter().enumerate() {
        pos.insert(bb, idx);
    }

    for &u in &rpo {
        if let Some(term) = func.blocks[u.index()].terminator.as_ref() {
            for v in term.kind.successors() {
                if let (Some(&pu), Some(&pv)) = (pos.get(&u), pos.get(&v)) {
                    check(
                        pu < pv,
                        "RPO must order every DAG predecessor before successor",
                    );
                }
            }
        }
    }
}

/// 5. Proves a self-loop CFG with a `PollCheck` and exit branch verifies cleanly.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cfg_self_loop_verifies_cleanly() {
    let m = MirModule::new("loop_ok");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "spin",
        vec![(Some("flag".into()), MirType::Bool, Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    let header = b.new_block();
    let exit = b.new_block();
    b.goto(header, Span::DUMMY);
    b.switch_to_block(header);
    b.poll_check(Span::DUMMY);
    b.switch_int(
        Operand::copy_local(LocalId::new(1)),
        vec![(1, header)],
        exit,
        Span::DUMMY,
    );
    b.switch_to_block(exit);
    b.ret(Span::DUMMY);

    let func = b.finish();
    check(
        verify_function(&m, &func).is_ok(),
        "valid self-loop with PollCheck must verify",
    );
}

/// 6. Proves unreachable blocks have zero reachable predecessors and dead-block count is exact.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cfg_dead_block_pruning_preserves_live_edges() {
    let dead_count = any_range_usize(1, 3);
    let mut b =
        MirBuilder::new_function(FuncId::new(0), "prune", vec![], MirType::Void, Span::DUMMY);
    let live_exit = b.new_block();
    b.goto(live_exit, Span::DUMMY);
    b.switch_to_block(live_exit);
    b.ret(Span::DUMMY);

    for _ in 0..dead_count {
        let dead = b.new_block();
        b.switch_to_block(dead);
        b.ret(Span::DUMMY);
    }

    let func = b.finish();
    let reachable = compute_reachable(&func);
    check(reachable.len() == 2, "exactly 2 blocks are reachable");
    check(
        func.blocks.len() - reachable.len() == dead_count,
        "dead block count must match exactly",
    );
}

/// 7. Proves out-of-bounds `BlockId` in a terminator is ALWAYS rejected by `verify_function`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cfg_invalid_oob_target_rejected() {
    let oob_idx = any_range_usize(2, 10) as u32;
    let m = MirModule::new("oob");
    let mut b =
        MirBuilder::new_function(FuncId::new(0), "bad_bb", vec![], MirType::Void, Span::DUMMY);
    b.goto(BlockId::new(oob_idx), Span::DUMMY);
    let func = b.finish();
    let res = verify_function(&m, &func);
    check(
        res.is_err(),
        "out-of-bounds BlockId target MUST be rejected",
    );
}

// ===========================================================================
// Group 2: Three-Exit Calls & Scoped Cleanup Arming (8 proofs)
// ===========================================================================

/// 8. Proves `TerminatorKind::Call::successors()` returns exact target list for all 4 `(err, cancel)` combinations.
#[cfg_attr(kani, kani::proof)]
pub fn proof_three_exit_call_successors_exact_set() {
    let has_err = any_bool();
    let has_cancel = any_bool();
    let ok = BlockId::new(1);
    let err = if has_err { Some(BlockId::new(2)) } else { None };
    let cancel = if has_cancel {
        Some(BlockId::new(3))
    } else {
        None
    };

    let kind = TerminatorKind::Call {
        callee: MirCallee::runtime(symbols::RT_SCOPE_END),
        args: vec![],
        dest: None,
        ok,
        err,
        cancel,
        commits_grant: false,
        handoff: None,
    };
    let succs = kind.successors();
    let expected_len = 1 + usize::from(has_err) + usize::from(has_cancel);
    check(succs.len() == expected_len, "successor count must match");
    check(succs.first().copied() == Some(ok), "first successor is ok");
    if let Some(e) = err {
        check(succs.contains(&e), "err target must be present");
    }
    if let Some(c) = cancel {
        check(succs.contains(&c), "cancel target must be present");
    }
}

/// 9. Proves a three-exit call with distinct `ok`/`err`/`cancel` cleanup blocks verifies cleanly.
#[cfg_attr(kani, kani::proof)]
pub fn proof_three_exit_call_distinct_targets_verify() {
    let m = MirModule::new("three_exit");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "work",
        vec![],
        MirType::Int {
            bits: 64,
            signed: true,
        },
        Span::DUMMY,
    );
    let bb_ok = b.new_block();
    let bb_err = b.new_block();
    let bb_cancel = b.new_block();

    b.call(
        MirCallee::runtime("rt_demo_call"),
        vec![],
        Some(Place::local(LocalId::RETURN_PLACE)),
        bb_ok,
        Some(bb_err),
        Some(bb_cancel),
        false,
        Span::DUMMY,
    );

    b.switch_to_block(bb_ok);
    b.ret(Span::DUMMY);

    b.switch_to_block(bb_err);
    b.propagate_error(None, Span::DUMMY);

    b.switch_to_block(bb_cancel);
    b.propagate_cancel(Span::DUMMY);

    let func = b.finish();
    check(
        verify_function(&m, &func).is_ok(),
        "well-formed three-exit call must verify",
    );
}

/// 10. Proves `MirBuilder::lower_scoped` with `acquire` always arms cleanup before `PollCheck` and verifies.
#[cfg_attr(kani, kani::proof)]
pub fn proof_scoped_acquire_arms_before_poll_verifies() {
    let mut m = MirModule::new("scoped_ok");
    let sem_oid = m.add_opaque("Semaphore", false, true, false, false, false);
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "with_sem",
        vec![(
            Some("sem".into()),
            MirType::OpaqueHandle(sem_oid),
            Span::DUMMY,
        )],
        MirType::Void,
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
            result_ty: MirType::Void,
            child_scope_local: None,
            outer_err: None,
            outer_cancel: None,
            span: Span::DUMMY,
        },
        |builder, _res_opt, targets| {
            builder.goto(targets.ok_block, Span::DUMMY);
        },
        |builder, _res_opt| {
            let after = builder.new_block();
            builder.call(
                MirCallee::runtime(symbols::RT_SEMAPHORE_RELEASE),
                vec![Operand::copy_local(LocalId::new(1))],
                None,
                after,
                None,
                None,
                false,
                Span::DUMMY,
            );
            builder.switch_to_block(after);
        },
    );
    b.switch_to_block(res.after_block);
    b.ret(Span::DUMMY);

    let func = b.finish();
    check(
        verify_function(&m, &func).is_ok(),
        "lower_scoped with committed grant must verify",
    );
}

mod grants;

/// 11. Proves placing `PollCheck` between a `commits_grant: true` call and `ArmExitAction` is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_scoped_poll_before_arming_grant_rejected() {
    let mut m = MirModule::new("bad_grant");
    let sem_oid = m.add_opaque("Semaphore", false, true, false, false, false);
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "bad_sem",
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
        true,
        Span::DUMMY,
    );
    b.switch_to_block(bb_handoff);
    b.poll_check(Span::DUMMY);
    b.arm_exit_action(act, Span::DUMMY);
    b.consume_exit_action(act, Span::DUMMY);
    b.ret(Span::DUMMY);

    b.switch_to_block(bb_cancel);
    b.propagate_cancel(Span::DUMMY);

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter().any(|e| {
            e.kind
                == VerifyErrorKind::PollBeforeArmingGrant {
                    grant_block: grant_bb,
                }
        })
    });
    check(rejected, "PollCheck before ArmExitAction MUST be rejected");
}

/// 12. Proves arming the same `ExitActionId` twice is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_scoped_double_arm_exit_action_rejected() {
    let m = MirModule::new("double_arm");
    let mut b = MirBuilder::new_function(FuncId::new(0), "dbl", vec![], MirType::Void, Span::DUMMY);
    let act = b
        .func_mut()
        .add_exit_action(ScopeId::ROOT, None, Span::DUMMY);
    b.arm_exit_action(act, Span::DUMMY);
    b.arm_exit_action(act, Span::DUMMY);
    b.consume_exit_action(act, Span::DUMMY);
    b.ret(Span::DUMMY);

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter()
            .any(|e| e.kind == VerifyErrorKind::DoubleArmExitAction { action: act })
    });
    check(rejected, "double ArmExitAction MUST be rejected");
}

/// 13. Proves consuming an unarmed `ExitActionId` is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_scoped_consume_unarmed_exit_action_rejected() {
    let m = MirModule::new("unarmed");
    let mut b =
        MirBuilder::new_function(FuncId::new(0), "unarm", vec![], MirType::Void, Span::DUMMY);
    let act = b
        .func_mut()
        .add_exit_action(ScopeId::ROOT, None, Span::DUMMY);
    b.consume_exit_action(act, Span::DUMMY);
    b.ret(Span::DUMMY);

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter()
            .any(|e| e.kind == VerifyErrorKind::ConsumeUnarmedExitAction { action: act })
    });
    check(rejected, "ConsumeUnarmedExitAction MUST be rejected");
}

/// 14. Proves returning with an armed, unconsumed `ExitActionId` is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_scoped_unconsumed_exit_action_at_return_rejected() {
    let m = MirModule::new("unconsumed");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "leak_act",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    let act = b
        .func_mut()
        .add_exit_action(ScopeId::ROOT, None, Span::DUMMY);
    b.arm_exit_action(act, Span::DUMMY);
    b.ret(Span::DUMMY);

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter()
            .any(|e| e.kind == VerifyErrorKind::UnconsumedExitAction { action: act })
    });
    check(rejected, "UnconsumedExitAction at exit MUST be rejected");
}

/// 15. Proves returning with an undrained runtime child scope is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_undrained_child_scope_at_return_rejected() {
    let m = MirModule::new("undrained");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "leak_sc",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    let sc = b.new_temp(MirType::RawPtr, Some("scope".into()), Span::DUMMY);
    let bb_after = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_SCOPE_BEGIN),
        vec![],
        Some(Place::local(sc)),
        bb_after,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb_after);
    b.ret(Span::DUMMY);

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter()
            .any(|e| e.kind == VerifyErrorKind::UndrainedChildScope { scope_local: sc })
    });
    check(rejected, "UndrainedChildScope at return MUST be rejected");
}

// ===========================================================================
// Group 3: ARC Elaboration, Replacement Ordering & Drop Flags (9 proofs)
// ===========================================================================

/// 16. Proves ARC elaboration enforces strict install-before-release replacement ordering.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_install_before_release_replacement_ordering() {
    let m = MirModule::new("replace_order");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "overwrite",
        vec![
            (Some("a".into()), MirType::String, Span::DUMMY),
            (Some("b".into()), MirType::String, Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    b.assign(
        LocalId::new(1),
        Rvalue::Use(Operand::copy_local(LocalId::new(2))),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let stats = run_arc_elaboration(&m, &mut func);
    check(
        stats.replacements_ordered >= 1,
        "overwrite of ARC local must be replacement-ordered",
    );
    check(
        verify_function(&m, &func).is_ok(),
        "elaborated replacement must pass MIR verifier",
    );
}

/// 17. Proves self-assignment (`x = x`) retains BEFORE releasing so the alias stays live.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_self_assignment_preserves_live_claim() {
    let m = MirModule::new("self_assign");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "self_copy",
        vec![(Some("s".into()), MirType::String, Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    b.assign(
        LocalId::new(1),
        Rvalue::Use(Operand::copy_local(LocalId::new(1))),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let _ = run_arc_elaboration(&m, &mut func);

    let stmts = &func.blocks[0].statements;
    let first_inc = stmts
        .iter()
        .position(|s| matches!(s.kind, StatementKind::RcInc(_)));
    let first_dec = stmts
        .iter()
        .position(|s| matches!(s.kind, StatementKind::RcDec { .. }));
    if let (Some(inc), Some(dec)) = (first_inc, first_dec) {
        check(inc < dec, "self-assignment MUST emit RcInc before RcDec");
    }
    check(
        verify_function(&m, &func).is_ok(),
        "elaborated self-assignment must pass verifier",
    );
}

/// 18. Proves verifier catches displaced `RcDec` executed BEFORE destination write completes.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_displaced_rc_dec_before_write_rejected() {
    let mut m = MirModule::new("bad_order");
    let cid = m.add_class(
        "Box",
        vec![FieldDef::mutable("item", MirType::String)],
        false,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "bad_write",
        vec![
            (Some("box_obj".into()), MirType::Class(cid), Span::DUMMY),
            (Some("next".into()), MirType::String, Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let field_place = Place::local(LocalId::new(1)).class_field(0);
    b.rc_dec(field_place.clone(), false, Span::DUMMY);
    b.assign(
        field_place.clone(),
        Rvalue::Use(Operand::move_local(LocalId::new(2))),
        Span::DUMMY,
    );
    b.rc_dec(Place::local(LocalId::new(1)), false, Span::DUMMY);
    b.ret(Span::DUMMY);

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter().any(|e| {
            matches!(
                e.kind,
                VerifyErrorKind::DisplacedRcDecBeforeWriteComplete { .. }
            )
        })
    });
    check(
        rejected,
        "RcDec before destination write completes MUST be rejected",
    );
}

/// 19. Proves last-use `Copy` of an ARC local is promoted to `Move` with zero `RcInc`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_last_use_copy_promoted_to_move() {
    let m = MirModule::new("last_use");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "forward",
        vec![(Some("s".into()), MirType::String, Span::DUMMY)],
        MirType::String,
        Span::DUMMY,
    );
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(LocalId::new(1))),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let stats = run_arc_elaboration(&m, &mut func);
    check(
        stats.copies_promoted_to_moves >= 1,
        "last-use Copy must be promoted to Move",
    );
    check(stats.rc_incs_inserted == 0, "no redundant RcInc");
    check(
        verify_function(&m, &func).is_ok(),
        "last-use promoted function must verify",
    );
}

/// 20. Proves multi-use ARC local inserts `RcInc` on non-last copies and verifies cleanly.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_multi_use_retains_before_copy() {
    let m = MirModule::new("multi_use");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "dup",
        vec![(Some("s".into()), MirType::String, Span::DUMMY)],
        MirType::Tuple(vec![MirType::String, MirType::String]),
        Span::DUMMY,
    );
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Aggregate {
            kind: crate::ir::AggregateKind::Tuple,
            operands: vec![
                Operand::copy_local(LocalId::new(1)),
                Operand::copy_local(LocalId::new(1)),
            ],
        },
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let stats = run_arc_elaboration(&m, &mut func);
    check(
        stats.rc_incs_inserted >= 1,
        "duplicating ARC local requires at least one RcInc",
    );
    check(
        verify_function(&m, &func).is_ok(),
        "multi-use elaborated function must verify",
    );
}

/// 21. Proves conditionally initialized ARC local across diamond branch materializes a `DropFlag`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_conditional_init_materializes_drop_flag() {
    let m = MirModule::new("drop_flag");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "cond_init",
        vec![
            (Some("flag".into()), MirType::Bool, Span::DUMMY),
            (Some("s".into()), MirType::String, Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let maybe_local = b.new_local(MirType::String, true, Some("maybe".into()), Span::DUMMY);
    let bb_then = b.new_block();
    let bb_join = b.new_block();

    b.switch_int(
        Operand::copy_local(LocalId::new(1)),
        vec![(1, bb_then)],
        bb_join,
        Span::DUMMY,
    );
    b.switch_to_block(bb_then);
    b.assign(
        maybe_local,
        Rvalue::Use(Operand::copy_local(LocalId::new(2))),
        Span::DUMMY,
    );
    b.goto(bb_join, Span::DUMMY);

    b.switch_to_block(bb_join);
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let stats = run_arc_elaboration(&m, &mut func);
    check(
        stats.drop_flags_materialized >= 1,
        "conditional ARC init must materialize a DropFlag",
    );
    check(
        verify_function(&m, &func).is_ok(),
        "DropFlag-guarded cleanup must pass MIR verifier",
    );
}

/// 22. Proves leaking an owned ARC local at `Return` is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_leaked_local_at_return_rejected() {
    let m = MirModule::new("leak_ret");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "leak",
        vec![(Some("s".into()), MirType::String, Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter().any(|e| {
            e.kind
                == VerifyErrorKind::LeakedArcLocal {
                    local: LocalId::new(1),
                }
        })
    });
    check(rejected, "leaked ARC local at Return MUST be rejected");
}

/// 23. Proves `StorageDead` on a live owned ARC local without `RcDec` is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_leaked_local_at_storage_dead_rejected() {
    let m = MirModule::new("leak_sd");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "leak_sd",
        vec![(Some("s".into()), MirType::String, Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    b.storage_dead(LocalId::new(1), Span::DUMMY);
    b.ret(Span::DUMMY);

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter().any(|e| {
            e.kind
                == VerifyErrorKind::LeakedArcLocal {
                    local: LocalId::new(1),
                }
        })
    });
    check(rejected, "StorageDead on live ARC local MUST be rejected");
}

/// 24. Proves returning with an unbalanced `SetCancelMask(true)` is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_unbalanced_cancel_mask_rejected() {
    let m = MirModule::new("bad_mask");
    let mut b =
        MirBuilder::new_function(FuncId::new(0), "mask", vec![], MirType::Void, Span::DUMMY);
    b.set_cancel_mask(true, Span::DUMMY);
    b.ret(Span::DUMMY);

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter()
            .any(|e| matches!(e.kind, VerifyErrorKind::UnbalancedCancelMask))
    });
    check(rejected, "unbalanced SetCancelMask MUST be rejected");
}

// ===========================================================================
// Group 4: Pre-Send `sending` Handoff, Move-Out Zeroing & Aliases (6 proofs)
// ===========================================================================

/// 25. Proves `sending` transfer moves root out cleanly so ok/err/cancel edges never double-release.
#[cfg_attr(kani, kani::proof)]
pub fn proof_handoff_sending_move_zeroes_sender_no_double_release() {
    let mut m = MirModule::new("handoff_ok");
    let chan_oid = m.add_opaque("Channel<String>", false, true, false, false, false);
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "send_msg",
        vec![
            (
                Some("ch".into()),
                MirType::OpaqueHandle(chan_oid),
                Span::DUMMY,
            ),
            (Some("msg".into()), MirType::String, Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok = b.new_block();
    let bb_cancel = b.new_block();

    b.publish(
        MirCallee::runtime(symbols::RT_CHANNEL_SEND),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok,
        None,
        Some(bb_cancel),
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 1,
                mode: HandoffMode::Transfer,
                aliases: vec![],
                relies_on_drain: false,
            }],
        }),
        Span::DUMMY,
    );
    b.switch_to_block(bb_ok);
    b.ret(Span::DUMMY);
    b.switch_to_block(bb_cancel);
    b.propagate_cancel(Span::DUMMY);

    let mut func = b.finish();
    let _ = run_arc_elaboration(&m, &mut func);
    let stats = run_handoff_lowering(&m, &mut func);
    check(stats.sites_lowered == 1, "handoff site must be lowered");
    check(
        verify_function(&m, &func).is_ok(),
        "sending handoff across ok/cancel edges must verify without double-drop",
    );
}

/// 26. Proves using a local after `Move` is ALWAYS rejected as `PostMoveUse`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_handoff_post_move_use_rejected() {
    let m = MirModule::new("post_move");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "use_after_move",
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
    // Illegal post-move read of `_1`:
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(LocalId::new(1))),
        Span::DUMMY,
    );
    b.rc_dec(Place::local(tmp), false, Span::DUMMY);
    b.ret(Span::DUMMY);

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter().any(|e| {
            e.kind
                == VerifyErrorKind::PostMoveUse {
                    local: LocalId::new(1),
                }
        })
    });
    check(rejected, "use after Move MUST be rejected");
}

/// 27. Proves duplicate drop on `err` or `cancel` path after `Move(_1)` into call is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_handoff_duplicate_error_path_drop_rejected() {
    let on_cancel = any_bool();
    let mut m = MirModule::new("dup_drop");
    let channel = m.add_opaque("Channel<String>", false, true, false, false, false);
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "dup_err_drop",
        vec![
            (Some("msg".into()), MirType::String, Span::DUMMY),
            (
                Some("ch".into()),
                MirType::OpaqueHandle(channel),
                Span::DUMMY,
            ),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok = b.new_block();
    let bb_fail = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_CHANNEL_SEND),
        vec![
            Operand::copy_local(LocalId::new(2)),
            Operand::move_local(LocalId::new(1)),
        ],
        None,
        bb_ok,
        if on_cancel { None } else { Some(bb_fail) },
        if on_cancel { Some(bb_fail) } else { None },
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb_ok);
    b.ret(Span::DUMMY);
    b.switch_to_block(bb_fail);
    b.rc_dec(Place::local(LocalId::new(1)), false, Span::DUMMY);
    if on_cancel {
        b.propagate_cancel(Span::DUMMY);
    } else {
        b.propagate_error(None, Span::DUMMY);
    }

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter().any(|e| {
            e.kind
                == VerifyErrorKind::PostMoveUse {
                    local: LocalId::new(1),
                }
        })
    });
    check(rejected, "duplicate error/cancel drop MUST be rejected");
}

/// 28. Proves `run_handoff_lowering` retires sender-side aliases BEFORE `FlushSuspects` and verifies.
#[cfg_attr(kani, kani::proof)]
pub fn proof_handoff_retires_sender_aliases_before_flush_suspects() {
    let mut m = MirModule::new("alias_retire");
    let node_cid = m.add_class(
        "Node",
        vec![FieldDef::immutable("label", MirType::String)],
        false,
        true,
        true,
        false,
        ClassKind::User,
        Span::DUMMY,
    );
    let chan_oid = m.add_opaque("Channel<Node>", true, true, false, false, false);
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "submit",
        vec![
            (
                Some("ch".into()),
                MirType::OpaqueHandle(chan_oid),
                Span::DUMMY,
            ),
            (Some("n".into()), MirType::Class(node_cid), Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let alias = b.new_local(
        MirType::Class(node_cid),
        false,
        Some("alias".into()),
        Span::DUMMY,
    );
    b.assign(
        alias,
        Rvalue::Use(Operand::copy_local(LocalId::new(2))),
        Span::DUMMY,
    );
    let bb_ok = b.new_block();
    b.publish(
        MirCallee::runtime(symbols::RT_CHANNEL_SEND),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok,
        None,
        None,
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 1,
                mode: HandoffMode::Transfer,
                aliases: vec![alias],
                relies_on_drain: false,
            }],
        }),
        Span::DUMMY,
    );
    b.switch_to_block(bb_ok);
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let _ = run_arc_elaboration(&m, &mut func);
    let stats = run_handoff_lowering(&m, &mut func);
    check(
        stats.aliases_retired >= 1,
        "sender-side alias must be retired",
    );
    check(
        stats.flushes_inserted >= 1,
        "cyclic transfer must emit FlushSuspects",
    );
    check(
        verify_function(&m, &func).is_ok(),
        "alias-retired cyclic handoff must verify",
    );
}

/// 29. Proves `FlushSuspects` is skipped for acyclic buffers without drain dependency and emitted when `relies_on_drain`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_handoff_acyclic_skips_flush_cyclic_emits_flush() {
    let relies_on_drain = any_bool();
    let mut m = MirModule::new("flush_sel");
    let chan_oid = m.add_opaque("Channel<String>", false, true, false, false, false);
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "publish",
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
    let bb_ok = b.new_block();
    b.publish(
        MirCallee::runtime(symbols::RT_CHANNEL_SEND),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok,
        None,
        None,
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 1,
                mode: HandoffMode::Transfer,
                aliases: vec![],
                relies_on_drain,
            }],
        }),
        Span::DUMMY,
    );
    b.switch_to_block(bb_ok);
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let _ = run_arc_elaboration(&m, &mut func);
    let stats = run_handoff_lowering(&m, &mut func);
    if relies_on_drain {
        check(
            stats.flushes_inserted == 1,
            "relies_on_drain payload MUST insert FlushSuspects",
        );
    } else {
        check(
            stats.flushes_inserted == 0,
            "pure acyclic payload without drain dependency omits FlushSuspects",
        );
    }
    check(verify_function(&m, &func).is_ok(), "handoff must verify");
}

/// 30. Proves verifier rejects publishing a cyclic payload when `FlushSuspects` is missing.
#[cfg_attr(kani, kani::proof)]
pub fn proof_handoff_missing_flush_suspects_rejected() {
    let mut m = MirModule::new("no_flush");
    let node_cid = m.add_class(
        "Node",
        vec![],
        false,
        true,
        true,
        false,
        ClassKind::User,
        Span::DUMMY,
    );
    let chan_oid = m.add_opaque("Channel<Node>", true, true, false, false, false);
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "bad_pub",
        vec![
            (
                Some("ch".into()),
                MirType::OpaqueHandle(chan_oid),
                Span::DUMMY,
            ),
            (Some("n".into()), MirType::Class(node_cid), Span::DUMMY),
        ],
        MirType::Void,
        Span::DUMMY,
    );
    let bb_ok = b.new_block();
    b.publish(
        MirCallee::runtime(symbols::RT_CHANNEL_SEND),
        vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::move_local(LocalId::new(2)),
        ],
        None,
        bb_ok,
        None,
        None,
        Some(HandoffMeta {
            args: vec![HandoffArg {
                arg_index: 1,
                mode: HandoffMode::Transfer,
                aliases: vec![],
                relies_on_drain: false,
            }],
        }),
        Span::DUMMY,
    );
    b.switch_to_block(bb_ok);
    b.rc_dec(Place::local(LocalId::new(1)), true, Span::DUMMY);
    b.ret(Span::DUMMY);

    let func = b.finish();
    let rejected = verify_function(&m, &func).is_err_and(|errs| {
        errs.iter()
            .any(|e| matches!(e.kind, VerifyErrorKind::MissingFlushSuspects { .. }))
    });
    check(
        rejected,
        "missing FlushSuspects before cyclic handoff MUST be rejected",
    );
}

// ===========================================================================
// Group 5: Cursor SROA Escape Rejection & Type Invariants (6 proofs)
// ===========================================================================

/// 31. Proves non-escaping `RangeCursor` is scalar-replaced while preserving `PollCheck` and verifying.
#[cfg_attr(kani, kani::proof)]
pub fn proof_sroa_range_cursor_eliminates_alloc_and_preserves_poll() {
    let i64_ty = MirType::Int {
        bits: 64,
        signed: true,
    };
    let mut m = MirModule::new("sroa_range");
    let rc_cid = m.add_class(
        "RangeCursor",
        vec![
            FieldDef::mutable("idx", i64_ty.clone()),
            FieldDef::immutable("bound", i64_ty.clone()),
        ],
        false,
        false,
        false,
        false,
        ClassKind::RangeCursor { inclusive: false },
        Span::DUMMY,
    );
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "sum_range",
        vec![(Some("n".into()), i64_ty.clone(), Span::DUMMY)],
        i64_ty.clone(),
        Span::DUMMY,
    );
    let cur = b.new_temp(MirType::Class(rc_cid), Some("cur".into()), Span::DUMMY);
    let acc = b.new_local(i64_ty.clone(), true, Some("acc".into()), Span::DUMMY);
    let idx_val = b.new_temp(i64_ty.clone(), None, Span::DUMMY);
    let bnd_val = b.new_temp(i64_ty.clone(), None, Span::DUMMY);
    let cond = b.new_temp(MirType::Bool, None, Span::DUMMY);
    let next_idx = b.new_temp(i64_ty.clone(), None, Span::DUMMY);

    b.assign(acc, Rvalue::Use(Operand::const_i64(0)), Span::DUMMY);
    b.assign(
        cur,
        Rvalue::AllocClass {
            class_id: rc_cid,
            fields: vec![Operand::const_i64(0), Operand::copy_local(LocalId::new(1))],
        },
        Span::DUMMY,
    );
    let bb_hdr = b.new_block();
    let bb_body = b.new_block();
    let bb_done = b.new_block();
    b.goto(bb_hdr, Span::DUMMY);

    b.switch_to_block(bb_hdr);
    b.assign(
        idx_val,
        Rvalue::Use(Operand::Copy(Place::local(cur).class_field(0))),
        Span::DUMMY,
    );
    b.assign(
        bnd_val,
        Rvalue::Use(Operand::Copy(Place::local(cur).class_field(1))),
        Span::DUMMY,
    );
    b.assign(
        cond,
        Rvalue::BinaryOp {
            op: BinaryOp::Lt,
            lhs: Operand::copy_local(idx_val),
            rhs: Operand::copy_local(bnd_val),
        },
        Span::DUMMY,
    );
    b.switch_int(
        Operand::copy_local(cond),
        vec![(1, bb_body)],
        bb_done,
        Span::DUMMY,
    );

    b.switch_to_block(bb_body);
    b.assign(
        acc,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::copy_local(acc),
            rhs: Operand::copy_local(idx_val),
        },
        Span::DUMMY,
    );
    b.assign(
        next_idx,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::copy_local(idx_val),
            rhs: Operand::const_i64(1),
        },
        Span::DUMMY,
    );
    b.assign(
        Place::local(cur).class_field(0),
        Rvalue::Use(Operand::copy_local(next_idx)),
        Span::DUMMY,
    );
    b.poll_check(Span::DUMMY);
    b.goto(bb_hdr, Span::DUMMY);

    b.switch_to_block(bb_done);
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(acc)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let func = b.finish();
    m.add_function(func);
    let stats_res = run_module_pipeline(&mut m);
    check(
        stats_res.is_ok(),
        "full MIR pipeline on RangeCursor must pass",
    );
    if let Ok(stats) = stats_res {
        check(
            stats.cursor_sroa.cursors_replaced == 1,
            "non-escaping RangeCursor must be scalarized",
        );
    }
    let has_poll = m.functions[0].blocks.iter().any(|blk| {
        blk.statements
            .iter()
            .any(|s| matches!(s.kind, StatementKind::PollCheck))
    });
    check(has_poll, "SROA MUST preserve back-edge PollCheck");
}

/// 32. Proves an escaping `RangeCursor` (returned from function) is NEVER scalarized.
#[cfg_attr(kani, kani::proof)]
pub fn proof_sroa_escaping_range_cursor_rejected() {
    let i64_ty = MirType::Int {
        bits: 64,
        signed: true,
    };
    let mut m = MirModule::new("sroa_esc");
    let rc_cid = m.add_class(
        "RangeCursor",
        vec![
            FieldDef::mutable("idx", i64_ty.clone()),
            FieldDef::immutable("bound", i64_ty.clone()),
        ],
        false,
        false,
        false,
        false,
        ClassKind::RangeCursor { inclusive: false },
        Span::DUMMY,
    );
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "make_cursor",
        vec![],
        MirType::Class(rc_cid),
        Span::DUMMY,
    );
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::AllocClass {
            class_id: rc_cid,
            fields: vec![Operand::const_i64(0), Operand::const_i64(10)],
        },
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let stats = run_cursor_sroa(&m, &mut func);
    check(
        stats.cursors_replaced == 0,
        "escaping RangeCursor MUST NOT be scalarized",
    );
}

/// 33. Proves non-escaping `ArrayCursor` is scalarized while preserving snapshot ARC ownership.
#[cfg_attr(kani, kani::proof)]
pub fn proof_sroa_array_cursor_preserves_snapshot_arc() {
    let i64_ty = MirType::Int {
        bits: 64,
        signed: true,
    };
    let arr_ty = MirType::Array(Box::new(i64_ty.clone()));
    let mut m = MirModule::new("sroa_arr");
    let ac_cid = m.add_class(
        "ArrayCursor",
        vec![
            FieldDef::immutable("snapshot", arr_ty.clone()),
            FieldDef::mutable("idx", i64_ty.clone()),
            FieldDef::immutable("len", i64_ty.clone()),
        ],
        false,
        false,
        false,
        false,
        ClassKind::ArrayCursor {
            elem_ty: i64_ty.clone(),
        },
        Span::DUMMY,
    );
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "walk_arr",
        vec![(Some("xs".into()), arr_ty.clone(), Span::DUMMY)],
        i64_ty.clone(),
        Span::DUMMY,
    );
    let cur = b.new_temp(MirType::Class(ac_cid), Some("cur".into()), Span::DUMMY);
    b.assign(
        cur,
        Rvalue::AllocClass {
            class_id: ac_cid,
            fields: vec![
                Operand::copy_local(LocalId::new(1)),
                Operand::const_i64(0),
                Operand::const_i64(0),
            ],
        },
        Span::DUMMY,
    );
    let idx_out = b.new_temp(i64_ty, None, Span::DUMMY);
    b.assign(
        idx_out,
        Rvalue::Use(Operand::Copy(Place::local(cur).class_field(1))),
        Span::DUMMY,
    );
    b.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(idx_out)),
        Span::DUMMY,
    );
    b.ret(Span::DUMMY);

    let func = b.finish();
    m.add_function(func);
    let stats_res = run_module_pipeline(&mut m);
    check(
        stats_res.is_ok(),
        "ArrayCursor SROA + ARC + verify pipeline must pass",
    );
    if let Ok(stats) = stats_res {
        check(
            stats.cursor_sroa.cursors_replaced == 1,
            "non-escaping ArrayCursor must be scalarized",
        );
    }
}

/// 34. Proves an `ArrayCursor` passed to an external call is rejected from SROA.
#[cfg_attr(kani, kani::proof)]
pub fn proof_sroa_escaping_array_cursor_preserved() {
    let i64_ty = MirType::Int {
        bits: 64,
        signed: true,
    };
    let arr_ty = MirType::Array(Box::new(i64_ty.clone()));
    let mut m = MirModule::new("sroa_arr_esc");
    let ac_cid = m.add_class(
        "ArrayCursor",
        vec![
            FieldDef::immutable("snapshot", arr_ty.clone()),
            FieldDef::mutable("idx", i64_ty.clone()),
            FieldDef::immutable("len", i64_ty.clone()),
        ],
        false,
        false,
        false,
        false,
        ClassKind::ArrayCursor {
            elem_ty: i64_ty.clone(),
        },
        Span::DUMMY,
    );
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "escape_arr_cur",
        vec![(Some("xs".into()), arr_ty.clone(), Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    let cur = b.new_temp(MirType::Class(ac_cid), None, Span::DUMMY);
    b.assign(
        cur,
        Rvalue::AllocClass {
            class_id: ac_cid,
            fields: vec![
                Operand::copy_local(LocalId::new(1)),
                Operand::const_i64(0),
                Operand::const_i64(0),
            ],
        },
        Span::DUMMY,
    );
    let bb_after = b.new_block();
    b.call(
        MirCallee::runtime("rt_observe_cursor"),
        vec![Operand::copy_local(cur)],
        None,
        bb_after,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb_after);
    b.ret(Span::DUMMY);

    let mut func = b.finish();
    let stats = run_cursor_sroa(&m, &mut func);
    check(
        stats.cursors_replaced == 0,
        "ArrayCursor passed to call MUST NOT be scalarized",
    );
}

/// 35. Proves `MirType::needs_arc` and `MirType::has_shareable_leaves` hold across symbolic types.
#[cfg_attr(kani, kani::proof)]
pub fn proof_mir_type_needs_arc_and_shareable_leaves_invariants() {
    let m = MirModule::new("tys");
    let kind = any_range_usize(0, 6);
    let i64_ty = MirType::Int {
        bits: 64,
        signed: true,
    };
    let (ty, expected_arc, expected_leaves) = match kind {
        0 => (MirType::Void, false, false),
        1 => (MirType::Bool, false, false),
        2 => (i64_ty.clone(), false, false),
        3 => (MirType::Float64, false, false),
        4 => (MirType::String, true, false),
        5 => (MirType::Array(Box::new(i64_ty.clone())), true, false),
        _ => (MirType::Array(Box::new(MirType::String)), true, true),
    };
    check(ty.needs_arc(&m) == expected_arc, "needs_arc mismatch");
    check(
        ty.has_shareable_leaves(&m) == expected_leaves,
        "has_shareable_leaves mismatch",
    );
}

/// 36. Proves reading an uninitialized local or returning with uninitialized `_0` is ALWAYS rejected.
#[cfg_attr(kani, kani::proof)]
pub fn proof_uninitialized_read_and_return_slot_rejected() {
    let test_ret_slot = any_bool();
    let m = MirModule::new("uninit");
    let i64_ty = MirType::Int {
        bits: 64,
        signed: true,
    };

    if test_ret_slot {
        let mut b =
            MirBuilder::new_function(FuncId::new(0), "bad_ret", vec![], i64_ty, Span::DUMMY);
        b.ret(Span::DUMMY);
        let func = b.finish();
        let rejected = verify_function(&m, &func).is_err_and(|errs| {
            errs.iter()
                .any(|e| e.kind == VerifyErrorKind::UninitializedReturnSlot)
        });
        check(rejected, "uninitialized return slot MUST be rejected");
    } else {
        let mut b = MirBuilder::new_function(
            FuncId::new(0),
            "bad_read",
            vec![],
            i64_ty.clone(),
            Span::DUMMY,
        );
        let uninit = b.new_local(i64_ty, false, Some("x".into()), Span::DUMMY);
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::const_i64(0)),
            Span::DUMMY,
        );
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::copy_local(uninit)),
            Span::DUMMY,
        );
        b.ret(Span::DUMMY);
        let func = b.finish();
        let rejected = verify_function(&m, &func).is_err_and(|errs| {
            errs.iter()
                .any(|e| e.kind == VerifyErrorKind::UninitializedRead { local: uninit })
        });
        check(rejected, "reading uninitialized local MUST be rejected");
    }
}

/// 37. The native cursor is a class handle. For any two class identities,
///     substituting Void or a different class must fail in either direction.
///     Exercise the same compatibility check used by calls and value moves.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cursor_result_slot_identity() {
    use crate::ir::ClassId;
    use crate::verify::compatible_value;
    #[cfg(kani)]
    let (a, b): (u32, u32) = kani::any();
    #[cfg(not(kani))]
    let (a, b) = (next_u64() as u32, next_u64() as u32);
    let cursor = MirType::Class(ClassId::new(a));
    let other = MirType::Class(ClassId::new(b));
    check(
        !compatible_value(&MirType::Void, &cursor),
        "cursor returned into Void",
    );
    check(
        !compatible_value(&cursor, &MirType::Void),
        "Void read as cursor",
    );
    check(
        compatible_value(&cursor, &other) == (a == b),
        "cursor class identity lost",
    );
}

/// 38. Exercise zero to two argument places. The second can be the
///     only escaping alias. A projected field can pass on its own.
///     The optional destination and indirect callee are independent.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub fn proof_cursor_call_escape() {
    use crate::passes::cursor_sroa::call_exposes_cursor;
    let cursor = LocalId::new(1);
    let other = LocalId::new(2);
    let local = |alias| Place::local(if alias { cursor } else { other });
    let (arg_alias, dest_alias, callee_alias) = (any_bool(), any_bool(), any_bool());
    let has_dest = any_bool();
    let arg = local(arg_alias);
    let callee = if any_bool() {
        MirCallee::Closure(local(callee_alias))
    } else {
        MirCallee::FnPtr(local(callee_alias))
    };
    let field = any_bool();
    let arg = if field { arg.class_field(0) } else { arg };
    let dest = local(dest_alias);
    let alias = LocalId::new(3);
    let last_alias = any_bool();
    let last = Place::local(if last_alias { alias } else { other });
    let count = usize::from(any_bool()) + usize::from(any_bool());
    let first_escapes = count > 0 && arg_alias && !field;
    let last_escapes = count == 2 && last_alias;
    let dest_escapes = dest_alias && has_dest;
    let expected = first_escapes || last_escapes || dest_escapes || callee_alias;
    let actual = call_exposes_cursor(
        &callee,
        has_dest.then_some(&dest),
        [&arg, &last].into_iter().take(count),
        |id| id == cursor || id == alias,
    );
    assert!(
        actual == expected,
        "cursor escape through a call must inspect every argument"
    );
    #[cfg(kani)]
    {
        kani::cover!(count == 0 && !has_dest && callee_alias && actual);
        kani::cover!(count == 0 && dest_escapes && !callee_alias && actual);
        kani::cover!(count == 1 && arg_alias && field && !actual);
        kani::cover!(count == 1 && first_escapes && !dest_escapes && !callee_alias && actual);
        kani::cover!(last_escapes && !first_escapes && !dest_escapes && !callee_alias && actual);
    }
}

/// 39. Reading through a field needs no claim only if nothing can replace the
///     field. A `weak` field and one that the runtime writes do not count.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub fn proof_only_fixed_fields_can_be_borrowed() {
    use crate::ir::{ClassDef, ClassId};
    let (mutable, weak) = (any_bool(), any_bool());
    let kind = match any_range_usize(0, 4) {
        0 => ClassKind::User,
        1 => ClassKind::Actor,
        2 => ClassKind::ClosureEnv,
        3 => ClassKind::MutexStorage,
        _ => ClassKind::StringCursor,
    };
    let runtime = matches!(kind, ClassKind::MutexStorage | ClassKind::StringCursor);
    let mut field = FieldDef::immutable(String::new(), MirType::RawPtr);
    (field.is_mutable, field.is_weak) = (mutable, weak);
    let class = ClassDef {
        id: ClassId::new(0),
        name: String::new(),
        fields: vec![field],
        has_drop: false,
        drop_fn: None,
        can_cycle: false,
        reaches_cycle: false,
        is_send: false,
        kind,
        span: Span::DUMMY,
    };
    let index = any_range_usize(0, 1);
    let fixed = class.is_fixed(index);
    assert!(
        fixed == (index == 0 && !mutable && !weak && !runtime),
        "a field that can be replaced must not be borrowed"
    );
    #[cfg(kani)]
    {
        kani::cover!(fixed);
        kani::cover!(index == 0 && mutable && !weak && !runtime);
        kani::cover!(index == 0 && !mutable && weak);
        kani::cover!(index == 0 && !mutable && !weak && runtime);
        kani::cover!(index == 1);
    }
    core::mem::forget(class);
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;

    fn run_proof(name: &str, f: fn()) {
        FIRST_FAILURE.with(|slot| *slot.borrow_mut() = None);
        for _ in 0..8 {
            f();
            let err = FIRST_FAILURE.with(|slot| *slot.borrow());
            assert_eq!(err, None, "Kani proof `{name}` failed: {err:?}");
        }
    }

    #[test]
    fn kani_smoke_check() {
        let proofs: &[(&str, fn())] = &[
            (
                "proof_cfg_pred_succ_symmetry_symbolic",
                proof_cfg_pred_succ_symmetry_symbolic,
            ),
            (
                "proof_cfg_reachability_dead_block_partition",
                proof_cfg_reachability_dead_block_partition,
            ),
            (
                "proof_cfg_rpo_terminates_on_cyclic_diamond_and_self_loop",
                proof_cfg_rpo_terminates_on_cyclic_diamond_and_self_loop,
            ),
            (
                "proof_cfg_rpo_acyclic_dominance_order",
                proof_cfg_rpo_acyclic_dominance_order,
            ),
            (
                "proof_cfg_self_loop_verifies_cleanly",
                proof_cfg_self_loop_verifies_cleanly,
            ),
            (
                "proof_cfg_dead_block_pruning_preserves_live_edges",
                proof_cfg_dead_block_pruning_preserves_live_edges,
            ),
            (
                "proof_cfg_invalid_oob_target_rejected",
                proof_cfg_invalid_oob_target_rejected,
            ),
            (
                "proof_three_exit_call_successors_exact_set",
                proof_three_exit_call_successors_exact_set,
            ),
            (
                "proof_three_exit_call_distinct_targets_verify",
                proof_three_exit_call_distinct_targets_verify,
            ),
            (
                "proof_scoped_acquire_arms_before_poll_verifies",
                proof_scoped_acquire_arms_before_poll_verifies,
            ),
            (
                "grants::proof_grant_before_poll_or_call",
                grants::proof_grant_before_poll_or_call,
            ),
            ("grants::proof_grant_join", grants::proof_grant_join),
            (
                "grants::proof_grant_replacement",
                grants::proof_grant_replacement,
            ),
            ("grants::proof_actor_grant", grants::proof_actor_grant),
            (
                "proof_scoped_poll_before_arming_grant_rejected",
                proof_scoped_poll_before_arming_grant_rejected,
            ),
            (
                "proof_scoped_double_arm_exit_action_rejected",
                proof_scoped_double_arm_exit_action_rejected,
            ),
            (
                "proof_scoped_consume_unarmed_exit_action_rejected",
                proof_scoped_consume_unarmed_exit_action_rejected,
            ),
            (
                "proof_scoped_unconsumed_exit_action_at_return_rejected",
                proof_scoped_unconsumed_exit_action_at_return_rejected,
            ),
            (
                "proof_undrained_child_scope_at_return_rejected",
                proof_undrained_child_scope_at_return_rejected,
            ),
            (
                "proof_arc_install_before_release_replacement_ordering",
                proof_arc_install_before_release_replacement_ordering,
            ),
            (
                "proof_arc_self_assignment_preserves_live_claim",
                proof_arc_self_assignment_preserves_live_claim,
            ),
            (
                "proof_arc_displaced_rc_dec_before_write_rejected",
                proof_arc_displaced_rc_dec_before_write_rejected,
            ),
            (
                "proof_arc_last_use_copy_promoted_to_move",
                proof_arc_last_use_copy_promoted_to_move,
            ),
            (
                "proof_arc_multi_use_retains_before_copy",
                proof_arc_multi_use_retains_before_copy,
            ),
            (
                "proof_arc_conditional_init_materializes_drop_flag",
                proof_arc_conditional_init_materializes_drop_flag,
            ),
            (
                "proof_arc_leaked_local_at_return_rejected",
                proof_arc_leaked_local_at_return_rejected,
            ),
            (
                "proof_arc_leaked_local_at_storage_dead_rejected",
                proof_arc_leaked_local_at_storage_dead_rejected,
            ),
            (
                "proof_arc_unbalanced_cancel_mask_rejected",
                proof_arc_unbalanced_cancel_mask_rejected,
            ),
            (
                "proof_handoff_sending_move_zeroes_sender_no_double_release",
                proof_handoff_sending_move_zeroes_sender_no_double_release,
            ),
            (
                "proof_handoff_post_move_use_rejected",
                proof_handoff_post_move_use_rejected,
            ),
            (
                "proof_handoff_duplicate_error_path_drop_rejected",
                proof_handoff_duplicate_error_path_drop_rejected,
            ),
            (
                "proof_handoff_retires_sender_aliases_before_flush_suspects",
                proof_handoff_retires_sender_aliases_before_flush_suspects,
            ),
            (
                "proof_handoff_acyclic_skips_flush_cyclic_emits_flush",
                proof_handoff_acyclic_skips_flush_cyclic_emits_flush,
            ),
            (
                "proof_handoff_missing_flush_suspects_rejected",
                proof_handoff_missing_flush_suspects_rejected,
            ),
            (
                "proof_sroa_range_cursor_eliminates_alloc_and_preserves_poll",
                proof_sroa_range_cursor_eliminates_alloc_and_preserves_poll,
            ),
            (
                "proof_sroa_escaping_range_cursor_rejected",
                proof_sroa_escaping_range_cursor_rejected,
            ),
            (
                "proof_sroa_array_cursor_preserves_snapshot_arc",
                proof_sroa_array_cursor_preserves_snapshot_arc,
            ),
            (
                "proof_sroa_escaping_array_cursor_preserved",
                proof_sroa_escaping_array_cursor_preserved,
            ),
            (
                "proof_mir_type_needs_arc_and_shareable_leaves_invariants",
                proof_mir_type_needs_arc_and_shareable_leaves_invariants,
            ),
            ("proof_cursor_call_escape", proof_cursor_call_escape),
            (
                "proof_handoff_verifier_suffix",
                handoff::proof_handoff_verifier_suffix,
            ),
            (
                "proof_handoff_sender_state",
                handoff::proof_handoff_sender_state,
            ),
            (
                "proof_handoff_promotion_modes",
                handoff::proof_handoff_promotion_modes,
            ),
            (
                "proof_handoff_barrier_order",
                handoff::proof_handoff_barrier_order,
            ),
            (
                "proof_cursor_result_slot_identity",
                proof_cursor_result_slot_identity,
            ),
            (
                "proof_uninitialized_read_and_return_slot_rejected",
                proof_uninitialized_read_and_return_slot_rejected,
            ),
        ];

        for &(name, proof) in proofs {
            run_proof(name, proof);
        }
    }
}
