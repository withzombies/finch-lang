//! The ways that an expression can take.

use finch_diagnostics::Span;

use super::{Decision, Walker, anchor, up_to, up_to_conditions};
use crate::ast::{BinaryOp, Block, CheckKind, Expr, ExprKind, IfCondition, MatchArm, UnaryOp};
use crate::places::flow::{End, Way, join};
use crate::places::{PlaceKind, Point};

impl Walker<'_> {
    /// The right side that has to run before `expr` can be `value`. So whoever
    /// misses what follows misses that right side first.
    pub(super) fn needed(&self, expr: &Expr, value: bool) -> Option<u32> {
        match &expr.without_parentheses().kind {
            ExprKind::Binary { op, rhs, .. } => {
                let needs_both = match op {
                    BinaryOp::And => value,
                    BinaryOp::Or => !value,
                    _ => false,
                };
                let own = self.rights.get(&expr.without_parentheses().span);
                let own = own.copied().filter(|_| needs_both)?;
                self.needed(rhs, value).or(Some(own))
            }
            ExprKind::Unary {
                op: UnaryOp::Not,
                operand,
            } => self.needed(operand, !value),
            _ => None,
        }
    }

    /// The same for all of `conditions`. If they do not hold, any of several can
    /// be the reason.
    pub(super) fn needed_by(&self, conditions: &[IfCondition], value: bool) -> Option<u32> {
        let needed = |condition: &IfCondition| match condition {
            IfCondition::Expr(test) => self.needed(test, value),
            IfCondition::Let { .. } | IfCondition::Case { .. } => None,
        };
        match conditions {
            [only] => needed(only),
            all if value => all.iter().rev().find_map(needed),
            _ => None,
        }
    }

    pub(super) fn conditions(&mut self, conditions: &[IfCondition]) {
        for condition in conditions {
            match condition {
                IfCondition::Expr(value) | IfCondition::Case { value, .. } => {
                    self.expression(value);
                }
                IfCondition::Let { value, .. } => {
                    if let Some(value) = value {
                        self.expression(value);
                    }
                }
            }
        }
    }

    pub(super) fn expressions<'e>(&mut self, all: impl IntoIterator<Item = &'e Expr>) {
        all.into_iter().for_each(|expr| self.expression(expr));
    }

    pub(super) fn expression(&mut self, expr: &Expr) {
        // The brace of a block is no code.
        if !matches!(expr.kind, ExprKind::Block(_)) {
            self.line(expr.span.start);
        }
        match &expr.kind {
            ExprKind::IntLit { .. }
            | ExprKind::FloatLit { .. }
            | ExprKind::BoolLit(_)
            | ExprKind::NilLit
            | ExprKind::StringLit(_)
            | ExprKind::Ident(_)
            | ExprKind::SelfVal
            | ExprKind::SelfType
            | ExprKind::Wildcard
            | ExprKind::ImplicitMember(_)
            | ExprKind::Error => {}
            ExprKind::InterpolatedString(parts) => {
                self.expressions(parts.iter().flat_map(|part| part.expressions()));
            }
            // A value that is missing stops the program, and that is no way out.
            ExprKind::Grouped(inner) | ExprKind::ForceUnwrap(inner) => self.expression(inner),
            ExprKind::Tuple(parts) => self.expressions(parts.iter().map(|part| &part.value)),
            ExprKind::ArrayLit(items) | ExprKind::SetLit(items) => self.expressions(items),
            ExprKind::DictLit(entries) => {
                self.expressions(entries.iter().flat_map(|(key, value)| [key, value]));
            }
            ExprKind::Unary { operand, .. } => self.expression(operand),
            ExprKind::Binary { op, lhs, rhs } => self.binary(expr.span, *op, lhs, rhs),
            ExprKind::FieldAccess { receiver, field } => {
                self.expression(receiver);
                self.line(field.span.start);
            }
            ExprKind::TupleIndex { receiver, .. } => self.expression(receiver),
            ExprKind::OptionalChain { receiver, .. } => self.chain(expr.span, receiver, expr, &[]),
            ExprKind::TypeApply { target, .. } => self.expression(target),
            ExprKind::Call { callee, args, .. } => {
                let args: Vec<_> = args.iter().map(|arg| &arg.value).collect();
                if let ExprKind::OptionalChain { receiver, .. } = &callee.kind {
                    self.chain(expr.span, receiver, callee, &args);
                } else if let Some((receiver, closure, body)) = map_error(callee, &args) {
                    self.expression(callee);
                    let decision = self.decision_of(receiver.span, closure.span);
                    let place = self.closure(PlaceKind::MapError, decision, body);
                    self.rights.insert(expr.span, place);
                } else {
                    self.expression(callee);
                    self.expressions(args);
                }
            }
            ExprKind::MethodSelector { receiver, .. } => {
                if let Some(receiver) = receiver {
                    self.expression(receiver);
                }
            }
            ExprKind::Index { receiver, index } => {
                self.expression(receiver);
                self.expression(index);
            }
            ExprKind::Propagate(inner) => {
                self.expression(inner);
                let at = anchor(Point::Error, expr.span);
                let mut decision = self.decision(expr.span);
                // The closure of `mapError` sees the error first.
                let call = inner.without_parentheses();
                if matches!(call.kind, ExprKind::Call { .. }) {
                    decision.after = self.rights.get(&call.span).copied();
                }
                self.way(PlaceKind::Error, decision, at, |_| {});
                self.leaves.function = true;
                self.here.end = End::Open;
            }
            ExprKind::Closure { body, .. } => {
                let decision = self.decision(expr.span);
                self.closure(PlaceKind::Closure, decision, body);
            }
            ExprKind::Block(block) => self.block(block),
            ExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => self.branches(expr.span, conditions, then_branch, else_branch.as_deref()),
            ExprKind::Match { subject, arms } => self.arms(subject, arms),
            ExprKind::Check { kind, expr, .. } => {
                self.expression(expr);
                match kind {
                    // It ends the test if there is no value.
                    CheckKind::Require => {
                        self.leaves.function = true;
                        self.here.end = End::Open;
                    }
                    CheckKind::Expect | CheckKind::TestCall | CheckKind::Drawn => {}
                }
            }
        }
    }

    fn closure(&mut self, kind: PlaceKind, decision: Decision, body: &Block) -> u32 {
        let (here, leaves) = (self.here, std::mem::take(&mut self.leaves));
        let place = self.enter(kind, decision, anchor(Point::Body, body.span));
        self.block(body);
        (self.here, self.leaves) = (here, leaves);
        place
    }

    pub(super) fn binary(&mut self, span: Span, op: BinaryOp, lhs: &Expr, rhs: &Expr) {
        self.expression(lhs);
        let kind = match op {
            BinaryOp::And => PlaceKind::AfterAnd,
            BinaryOp::Or => PlaceKind::AfterOr,
            BinaryOp::Coalesce => PlaceKind::AfterNil,
            BinaryOp::Add
            | BinaryOp::Sub
            | BinaryOp::Mul
            | BinaryOp::Div
            | BinaryOp::Rem
            | BinaryOp::WrapAdd
            | BinaryOp::WrapSub
            | BinaryOp::WrapMul
            | BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::BitAnd
            | BinaryOp::BitOr
            | BinaryOp::BitXor
            | BinaryOp::Shl
            | BinaryOp::Shr
            | BinaryOp::RangeHalfOpen
            | BinaryOp::RangeClosed => return self.expression(rhs),
        };
        let start = self.here;
        let mut decision = self.decision_of(Span::new(span.file, span.start, rhs.span.start), span);
        decision.after = match op {
            BinaryOp::And => self.needed(lhs, true),
            BinaryOp::Or => self.needed(lhs, false),
            // The second default comes after the first one.
            BinaryOp::Coalesce => self.rights.get(&lhs.without_parentheses().span).copied(),
            _ => None,
        };
        let at = anchor(Point::Right, span);
        let right = self.way(kind, decision, at, |this| this.expression(rhs));
        if let Way::Marked { start, .. } = right {
            self.rights.insert(span, start);
        }
        self.here = join(start, &[right, Way::Empty]);
    }

    /// `receiver?.member`, or a call of the member. `span` is that of the whole.
    pub(super) fn chain(&mut self, span: Span, receiver: &Expr, member: &Expr, args: &[&Expr]) {
        self.expression(receiver);
        let start = self.here;
        let decision = self.decision_of(member.span, span);
        let at = anchor(Point::Then, span);
        let rest = self.way(PlaceKind::Chain, decision, at, |this| {
            this.line(member.span.end);
            this.expressions(args.iter().copied());
        });
        let at = anchor(Point::Else, span);
        let past = self.way(PlaceKind::PastChain, decision, at, |_| {});
        self.here = join(start, &[rest, past]);
    }

    pub(super) fn branches(
        &mut self,
        span: Span,
        conditions: &[IfCondition],
        then_branch: &Block,
        else_branch: Option<&Expr>,
    ) {
        self.conditions(conditions);
        let start = self.here;
        let mut decision = self.decision_of(up_to_conditions(span, conditions), span);
        decision.after = self.needed_by(conditions, true);
        let at = anchor(Point::Then, span);
        let yes = self.way(PlaceKind::Then, decision, at, |this| {
            this.block(then_branch);
        });
        decision.after = self.needed_by(conditions, false);
        let at = anchor(Point::Else, span);
        let no = match else_branch {
            Some(other) => self.way(PlaceKind::Else, decision, at, |this| this.expression(other)),
            None => self.way(PlaceKind::PastIf, decision, at, |_| {}),
        };
        self.here = join(start, &[yes, no]);
    }

    pub(super) fn arms(&mut self, subject: &Expr, arms: &[MatchArm]) {
        self.expression(subject);
        self.decisions += 1;
        let number = self.decisions;
        let mut start = self.here;
        let mut ways = Vec::with_capacity(arms.len());
        for arm in arms {
            let mut head = arm.pattern.span;
            let guard = arm.guard.as_ref();
            if let Some(guard) = guard {
                head = guard.span;
                self.expression(guard);
                start = self.here;
            }
            let decision = Decision {
                number,
                after: guard.and_then(|guard| self.needed(guard, true)),
                text: up_to(arm.span, head),
                span: arm.span,
            };
            let at = anchor(Point::Arm, arm.span);
            ways.push(
                self.way(PlaceKind::Arm, decision, at, |this| match arm.block() {
                    Some(block) => this.block(block),
                    None => this.expression(&arm.body),
                }),
            );
        }
        self.here = join(start, &ways);
    }
}

/// The parts of `receiver.mapError { ... }`: the receiver, the closure and its body.
fn map_error<'e>(callee: &'e Expr, args: &[&'e Expr]) -> Option<(&'e Expr, &'e Expr, &'e Block)> {
    let (ExprKind::FieldAccess { receiver, field }, [closure]) = (&callee.kind, args) else {
        return None;
    };
    match &closure.kind {
        ExprKind::Closure { body, .. } if field.name == "mapError" => {
            Some((receiver, closure, body))
        }
        _ => None,
    }
}
