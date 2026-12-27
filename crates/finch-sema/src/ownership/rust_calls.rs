//! Rust handles use the wrapper's ownership contract. A borrow ends when
//! the wrapper returns, including on a pool thread. A consuming operation
//! moves the box out of its Finch handle and invalidates every old alias.

use super::{CallTarget, Checker, Diagnostic, HirExpr, HirExprKind, Roots, State, Ty};
use crate::module_loader::RustFunctionAbi;
use finch_diagnostics::{Span, codes};

pub(super) struct RustCall<'a> {
    abi: &'a RustFunctionAbi,
    /// The first direct argument for each known alias. Projections can be
    /// ambiguous, so codegen also checks actual pointers before borrowing.
    borrows: Vec<(Roots, Span, bool)>,
}

impl<'a> RustCall<'a> {
    pub(super) fn new(ctx: &'a super::SemaContext, target: &CallTarget) -> Option<Self> {
        let CallTarget::ExternalFfi { c_symbol, .. } = target else {
            return None;
        };
        Some(Self {
            abi: ctx.rust_functions.get(c_symbol)?,
            borrows: Vec::new(),
        })
    }

    pub(super) fn consumes(&self, position: usize) -> bool {
        self.abi.consumed.contains(&position)
    }

    pub(super) fn receiver(
        &mut self,
        checker: &mut Checker<'_>,
        receiver: &HirExpr,
        state: &mut State,
    ) -> Roots {
        // Receiver spelling stays `file.finish()`. Apply exactly the same
        // transfer and forwarding checks as an explicit `move file`.
        if self.consumes(0)
            && let HirExprKind::Local(id) = receiver.kind
        {
            return checker.transfer(id, receiver.span, state);
        }
        let roots = checker.expr(receiver, state);
        if self.consumes(0) {
            if !matches!(receiver.kind, HirExprKind::Move { .. })
                && !checker.fresh_argument(receiver, &roots, state)
            {
                checker.emit(
                    receiver.span,
                    codes::E0412,
                    Diagnostic::error("a Rust method taking `self` needs an owned receiver")
                        .with_primary_label(receiver.span, "this method consumes the Rust handle")
                        .with_help(
                            "bind the owned handle to a local name before calling the method",
                        ),
                );
            }
        } else {
            self.check_borrow(checker, 0, receiver, &roots);
        }
        roots
    }

    pub(super) fn check_borrow(
        &mut self,
        checker: &mut Checker<'_>,
        position: usize,
        arg: &HirExpr,
        roots: &Roots,
    ) {
        if !matches!(arg.ty, Ty::Opaque { .. })
            || !matches!(arg.kind, HirExprKind::Local(_))
            || self.consumes(position)
        {
            return;
        }
        let exclusive = self.abi.exclusive.contains(&position);
        if let Some((_, previous, _)) = self.borrows.iter().find(|(earlier, _, unique)| {
            (exclusive || *unique) && !roots.is_empty() && earlier == roots
        }) {
            checker.emit(
                arg.span,
                codes::E0412,
                Diagnostic::error("a mutable Rust borrow overlaps another argument")
                    .with_primary_label(arg.span, "this handle may already be borrowed")
                    .with_secondary_label(*previous, "the earlier borrow lasts through the call"),
            );
        }
        self.borrows.push((roots.clone(), arg.span, exclusive));
    }
}
