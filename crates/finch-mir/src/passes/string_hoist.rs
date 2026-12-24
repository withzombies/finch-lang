//! Hoist repeated and loop-invariant non-empty string literals into dominating
//! task-local temporaries before borrowing and ARC elaboration.
//!
//! Each evaluation of a non-empty `MirConst::String` allocates a `BufferHeader`
//! and validates UTF-8. Hoisting a literal out of loops (or to the dominator
//! LCA of multiple evaluations in one function) allocates a single task-local
//! buffer (`count == 1`), lets `borrow::locals` lend it across loop bodies with
//! zero retains/releases, and drops it cleanly when dead with zero cross-task
//! atomic contention and zero process-exit leaks.

use std::collections::{HashMap, HashSet};

use finch_diagnostics::Span;

use crate::ir::{
    BlockId, LocalId, LocalKind, MirConst, MirFunction, MirModule, MirType, Operand, Place, Rvalue,
    ScopeId, Statement, StatementKind,
};

struct LiteralGroup {
    text: String,
    first_span: Span,
    /// `(block_index, stmt_index)` of every `StatementKind::Assign` using this literal.
    sites: Vec<(usize, usize)>,
}

/// Hoists loop-invariant and repeated non-empty string literals in `func`.
/// Leaves read-only literal locals (`borrow::static_string_locals`) untouched so
/// codegen lowers them directly to zero-allocation static `BufferHeader`s.
pub fn run_string_hoist(module: &MirModule, func: &mut MirFunction) -> usize {
    let n = func.blocks.len();
    if func.is_exit_action || n == 0 {
        return 0;
    }

    let (rpo, rpo_pos, succs, preds) = reachable_cfg(func);
    if rpo.is_empty() {
        return 0;
    }

    let static_lits: HashSet<LocalId> = super::borrow::static_string_locals(module, func)
        .into_iter()
        .collect();

    // 1. Collect non-empty `MirConst::String` occurrences in reachable `Assign` statements.
    let mut groups: Vec<LiteralGroup> = Vec::new();
    let mut by_text: HashMap<String, usize> = HashMap::new();
    for &bb in &rpo {
        let Some(block) = func.blocks.get(bb) else {
            continue;
        };
        for (stmt_idx, stmt) in block.statements.iter().enumerate() {
            if let StatementKind::Assign { dest, value } = &stmt.kind {
                if dest.whole().is_some_and(|l| static_lits.contains(&l)) {
                    continue;
                }
                value.for_each_operand(|op| {
                    if let Operand::Const(MirConst::String(s)) = op
                        && !s.is_empty()
                    {
                        if let Some(&idx) = by_text.get(s) {
                            if let Some(group) = groups.get_mut(idx) {
                                group.sites.push((bb, stmt_idx));
                            }
                        } else {
                            let idx = groups.len();
                            by_text.insert(s.clone(), idx);
                            groups.push(LiteralGroup {
                                text: s.clone(),
                                first_span: stmt.span,
                                sites: vec![(bb, stmt_idx)],
                            });
                        }
                    }
                });
            }
        }
    }

    if groups.is_empty() {
        return 0;
    }

    let in_loop = compute_loop_blocks(n, &rpo, &succs);
    let any_candidate = groups
        .iter()
        .any(|g| g.sites.len() >= 2 || g.sites.first().is_some_and(|&(bb, _)| in_loop[bb]));
    if !any_candidate {
        return 0;
    }

    let idom = compute_dominators(n, &rpo, &rpo_pos, &preds);

    // 2. Choose dominating hoist target for each candidate literal.
    let mut hoisted_local_by_text: HashMap<String, LocalId> = HashMap::new();
    let mut insertions_by_block: HashMap<usize, Vec<(usize, Statement)>> = HashMap::new();
    let mut hoisted_count = 0usize;

    for group in groups {
        let Some(&(first_bb, _)) = group.sites.first() else {
            continue;
        };
        if group.sites.len() < 2 && !in_loop[first_bb] {
            continue;
        }
        let mut target_bb = first_bb;
        for &(bb, _) in group.sites.iter().skip(1) {
            target_bb = dom_lca(target_bb, bb, &idom, &rpo_pos);
        }
        while in_loop[target_bb] && idom[target_bb] != target_bb {
            target_bb = idom[target_bb];
        }
        if in_loop[target_bb] && group.sites.len() < 2 {
            continue;
        }

        let insert_idx = group
            .sites
            .iter()
            .filter(|&&(bb, _)| bb == target_bb)
            .map(|&(_, stmt_idx)| stmt_idx)
            .min()
            .unwrap_or_else(|| func.blocks.get(target_bb).map_or(0, |b| b.statements.len()));

        let local = func.add_local(
            MirType::String,
            LocalKind::Temp,
            false,
            None,
            group.first_span,
            ScopeId::ROOT,
        );
        let init_stmt = Statement::assign(
            Place::local(local),
            Rvalue::Use(Operand::Const(MirConst::String(group.text.clone()))),
            group.first_span,
        );
        hoisted_local_by_text.insert(group.text, local);
        insertions_by_block
            .entry(target_bb)
            .or_default()
            .push((insert_idx, init_stmt));
        hoisted_count += 1;
    }

    if hoisted_local_by_text.is_empty() {
        return 0;
    }

    // 3. Rewrite the collected uses of hoisted literals to `Copy(local)`. A
    // static literal was not a site, so the hoisted local need not dominate it.
    for &bb in &rpo {
        let Some(block) = func.blocks.get_mut(bb) else {
            continue;
        };
        for stmt in &mut block.statements {
            if let StatementKind::Assign { dest, value } = &mut stmt.kind {
                if dest.whole().is_some_and(|l| static_lits.contains(&l)) {
                    continue;
                }
                value.for_each_operand_mut(|op| {
                    let replacement = match op {
                        Operand::Const(MirConst::String(s)) => {
                            hoisted_local_by_text.get(s).copied()
                        }
                        _ => None,
                    };
                    if let Some(local) = replacement {
                        *op = Operand::copy_local(local);
                    }
                });
            }
        }
    }

    // 4. Splice hoisted initializers into their dominating blocks in one linear pass per block.
    for (bb, mut inserts) in insertions_by_block {
        let Some(block) = func.blocks.get_mut(bb) else {
            continue;
        };
        inserts.sort_by_key(|(pos, _)| *pos);
        let old_stmts = std::mem::take(&mut block.statements);
        let mut new_stmts = Vec::with_capacity(old_stmts.len() + inserts.len());
        let mut ins_iter = inserts.into_iter().peekable();
        for (idx, stmt) in old_stmts.into_iter().enumerate() {
            while let Some((_, init_stmt)) = ins_iter.next_if(|(pos, _)| *pos <= idx) {
                new_stmts.push(init_stmt);
            }
            new_stmts.push(stmt);
        }
        for (_, init_stmt) in ins_iter {
            new_stmts.push(init_stmt);
        }
        block.statements = new_stmts;
    }

    hoisted_count
}

type Cfg = (Vec<usize>, Vec<usize>, Vec<Vec<usize>>, Vec<Vec<usize>>);

/// Computes reverse post-order (`rpo`), RPO index (`rpo_pos`), and reachable
/// successor/predecessor adjacency lists from [`BlockId::ENTRY`].
fn reachable_cfg(func: &MirFunction) -> Cfg {
    let n = func.blocks.len();
    let entry = BlockId::ENTRY.index();
    let mut visited = vec![false; n];
    let mut postorder = Vec::with_capacity(n);
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];

    for (idx, block) in func.blocks.iter().enumerate() {
        if let Some(term) = &block.terminator {
            let mut edges = Vec::new();
            for s in term.kind.successors() {
                let target = s.index();
                if target < n && !edges.contains(&target) {
                    edges.push(target);
                }
            }
            succs[idx] = edges;
        }
    }

    if entry < n {
        let mut stack = vec![(entry, 0usize)];
        visited[entry] = true;
        while let Some((u, edge_idx)) = stack.last_mut() {
            let u_val = *u;
            if let Some(&v) = succs[u_val].get(*edge_idx) {
                *edge_idx += 1;
                if !visited[v] {
                    visited[v] = true;
                    stack.push((v, 0));
                }
            } else {
                postorder.push(u_val);
                stack.pop();
            }
        }
    }

    postorder.reverse();
    let rpo = postorder;
    let mut rpo_pos = vec![usize::MAX; n];
    for (pos, &bb) in rpo.iter().enumerate() {
        rpo_pos[bb] = pos;
    }

    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &u in &rpo {
        for &v in &succs[u] {
            if visited[v] {
                preds[v].push(u);
            }
        }
    }

    (rpo, rpo_pos, succs, preds)
}

/// Iterative Tarjan SCC marking every block that belongs to a cycle (size >= 2 or self-loop).
fn compute_loop_blocks(n: usize, rpo: &[usize], succs: &[Vec<usize>]) -> Vec<bool> {
    let mut in_loop = vec![false; n];
    let mut index = vec![0usize; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack = Vec::new();
    let mut dfs_stack: Vec<(usize, usize)> = Vec::new();
    let mut next_index = 1usize;

    for &root in rpo {
        if index[root] != 0 {
            continue;
        }
        index[root] = next_index;
        lowlink[root] = next_index;
        next_index += 1;
        on_stack[root] = true;
        tarjan_stack.push(root);
        dfs_stack.push((root, 0));

        while let Some((u, edge_idx)) = dfs_stack.last_mut() {
            let u_val = *u;
            if let Some(&v) = succs[u_val].get(*edge_idx) {
                *edge_idx += 1;
                if index[v] == 0 {
                    index[v] = next_index;
                    lowlink[v] = next_index;
                    next_index += 1;
                    on_stack[v] = true;
                    tarjan_stack.push(v);
                    dfs_stack.push((v, 0));
                } else if on_stack[v] && index[v] < lowlink[u_val] {
                    lowlink[u_val] = index[v];
                }
            } else {
                dfs_stack.pop();
                if let Some(&(parent, _)) = dfs_stack.last()
                    && lowlink[u_val] < lowlink[parent]
                {
                    lowlink[parent] = lowlink[u_val];
                }
                if lowlink[u_val] == index[u_val] {
                    let mut scc = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        scc.push(w);
                        if w == u_val {
                            break;
                        }
                    }
                    let cyclic =
                        scc.len() >= 2 || (scc.len() == 1 && succs[u_val].contains(&u_val));
                    if cyclic {
                        for w in scc {
                            in_loop[w] = true;
                        }
                    }
                }
            }
        }
    }

    in_loop
}

/// Cooper-Harvey-Kennedy iterative immediate-dominator computation over RPO.
fn compute_dominators(
    n: usize,
    rpo: &[usize],
    rpo_pos: &[usize],
    preds: &[Vec<usize>],
) -> Vec<usize> {
    let mut idom = vec![usize::MAX; n];
    let Some(&entry) = rpo.first() else {
        return idom;
    };
    idom[entry] = entry;

    let mut changed = true;
    while changed {
        changed = false;
        for &b in rpo.iter().skip(1) {
            let mut new_idom = usize::MAX;
            for &p in &preds[b] {
                if idom[p] != usize::MAX {
                    new_idom = if new_idom == usize::MAX {
                        p
                    } else {
                        dom_lca(p, new_idom, &idom, rpo_pos)
                    };
                }
            }
            if new_idom != usize::MAX && idom[b] != new_idom {
                idom[b] = new_idom;
                changed = true;
            }
        }
    }

    idom
}

fn dom_lca(mut a: usize, mut b: usize, idom: &[usize], rpo_pos: &[usize]) -> usize {
    while a != b {
        while rpo_pos[a] > rpo_pos[b] {
            let next = idom[a];
            if next == a || next == usize::MAX {
                return a;
            }
            a = next;
        }
        while rpo_pos[b] > rpo_pos[a] {
            let next = idom[b];
            if next == b || next == usize::MAX {
                return b;
            }
            b = next;
        }
    }
    a
}
