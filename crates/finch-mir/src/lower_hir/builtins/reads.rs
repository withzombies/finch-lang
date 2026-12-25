//! Find the blocks under a lock that only read the guarded value.
//!
//! `withLock` has one form for reading and writing, so a block that reads ends
//! with the value as it got it: `{ held in (held, held.count) }`. Nothing has
//! to be stored then, and the block can return its reply alone.

use finch_sema::visit::mutable::{self as visit, Visitor};
use finch_sema::{HirBlock, HirExpr, HirExprKind, HirStmt, HirStmtKind, LocalId, Ty};

/// The same closure without the guarded values in its results, or nothing if
/// one of them could be another value.
pub(super) fn reply_only(work: &HirExpr) -> Option<HirExpr> {
    if !matches!(work.kind, HirExprKind::Closure { .. }) {
        return None;
    }
    let mut only = work.clone();
    let HirExprKind::Closure {
        params,
        ret_ty,
        body,
        ..
    } = &mut only.kind
    else {
        return None;
    };
    let states = params.iter().map(|param| param.local_id).collect();
    let Ty::Tuple(parts) = &*ret_ty else {
        return None;
    };
    let [_, reply] = parts.as_slice() else {
        return None;
    };
    let mut results = Results {
        states,
        reply: reply.ty.clone(),
        unchanged: true,
    };
    visit::visit_block(body, &mut results);
    let unchanged = results.block(body) && results.unchanged;
    *ret_ty = results.reply;
    unchanged.then_some(only)
}

struct Results {
    states: Vec<LocalId>,
    reply: Ty,
    /// Whether this holds for every `return` so far.
    unchanged: bool,
}

impl Visitor for Results {
    fn statement(&mut self, statement: &mut HirStmt) {
        if let HirStmtKind::Return(value) = &mut statement.kind {
            self.unchanged &= value.as_mut().is_some_and(|value| self.expr(value));
        }
    }

    /// A `return` in another closure does not leave this one.
    fn expression(&mut self, expr: &mut HirExpr) -> bool {
        !matches!(expr.kind, HirExprKind::Closure { .. })
    }
}

impl Results {
    /// Leave only the reply in a result. Returns false if it is another value.
    fn expr(&self, expr: &mut HirExpr) -> bool {
        if expr.ty == Ty::Never {
            return true;
        }
        let unchanged = match &mut expr.kind {
            HirExprKind::Tuple(parts) => {
                let [value, _] = parts.as_slice() else {
                    return false;
                };
                if !self.is_unchanged(value) {
                    return false;
                }
                let Some(reply) = parts.pop() else {
                    return false;
                };
                *expr = reply;
                return true;
            }
            HirExprKind::Block(block) => self.block(block),
            HirExprKind::If {
                then_branch,
                else_branch: Some(other),
                ..
            } => self.block(then_branch) && self.expr(other),
            HirExprKind::Match { arms, .. } => arms.iter_mut().all(|arm| self.expr(&mut arm.body)),
            _ => false,
        };
        expr.ty = self.reply.clone();
        unchanged
    }

    fn block(&self, block: &mut HirBlock) -> bool {
        if block.ty == Ty::Never {
            return true;
        }
        block.ty = self.reply.clone();
        (block.tail_expr.as_mut()).is_some_and(|tail| self.expr(tail))
    }

    /// Several values come back as a tuple in their own order.
    fn is_unchanged(&self, value: &HirExpr) -> bool {
        let is = |value: &HirExpr, state: &LocalId| matches!(&value.kind, HirExprKind::Local(id) if id == state);
        match (self.states.as_slice(), &value.kind) {
            ([state], _) => is(value, state),
            (states, HirExprKind::Tuple(values)) => {
                values.len() == states.len() && values.iter().zip(states).all(|(v, s)| is(v, s))
            }
            _ => false,
        }
    }
}
