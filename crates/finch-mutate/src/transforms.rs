//! The transforms of the catalog. Each one is known from other engines.

use crate::interface::Operator::{
    Add, And, BitAnd, BitOr, BitXor, Closed, Div, Eq, Ge, Gt, HalfOpen, Le, Lt, Mul, Ne, Or, Rem,
    Shl, Shr, Sub, WrapAdd, WrapSub,
};
use crate::interface::{Make, Number, Operator, Place, Sign, Statement, Transform};

/// A kind whose changes are rows of `stdlib/mutations.tsv`.
pub struct Library(pub &'static str);

impl Transform for Library {
    fn name(&self) -> &'static str {
        self.0
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        for neighbor in here.neighbors().filter(|row| row.kind == self.0) {
            make.neighbor(neighbor);
        }
    }
}

/// The operator of `a + b` and of `a += b`.
fn operator(here: Place<'_>) -> Option<Operator> {
    let binary = here.binary().map(|(operator, ..)| operator);
    binary.or_else(|| here.update())
}

/// A statement that is left out.
pub struct LeftOut {
    pub name: &'static str,
    pub statement: Statement,
}

impl Transform for LeftOut {
    fn name(&self) -> &'static str {
        self.name
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        if here.statement() == Some(self.statement) {
            make.left_out();
        }
    }

    fn unseen(&self, _form: &str) -> &'static str {
        "it runs no round"
    }
}

/// `continue` as `break`. The other way mostly asks for nothing: the rest of the
/// rounds changes nothing, or never ends.
pub struct Jump;

impl Transform for Jump {
    fn name(&self) -> &'static str {
        "jump"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        if here.statement() == Some(Statement::Continue) {
            make.ends_loop();
        }
    }
}

pub struct Ignore;

impl Transform for Ignore {
    fn name(&self) -> &'static str {
        "ignore"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        if here.is_try() {
            make.ignored();
        }
    }

    fn unseen(&self, _form: &str) -> &'static str {
        "it never fails"
    }
}

pub struct Missing;

impl Transform for Missing {
    fn name(&self) -> &'static str {
        "missing"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        if here.is_unwrapped() {
            make.nil();
        }
    }

    fn unseen(&self, _form: &str) -> &'static str {
        "it is always `nil`"
    }
}

/// `a ?? b` as `b`. The rows for `unwrapOr` belong to the same kind.
pub struct Fallback;

impl Transform for Fallback {
    fn name(&self) -> &'static str {
        "fallback"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        if let Some((Operator::Fallback, _, second)) = here.binary() {
            make.only(second);
        }
        Library(self.name()).forms(here, make);
    }
}

pub struct Condition;

impl Transform for Condition {
    fn name(&self) -> &'static str {
        "condition"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        // `flag` changes a written `true`.
        if here.is_condition() && here.truth().is_none() {
            // `security` says more of a check that always succeeds.
            if here.neighbors().all(|neighbor| neighbor.instead != "true") {
                make.truth(true);
            }
            make.truth(false);
        }
    }

    fn unseen(&self, form: &str) -> &'static str {
        if form == "true" {
            "it is always true"
        } else {
            "it is always false"
        }
    }
}

pub struct Negate;

impl Transform for Negate {
    fn name(&self) -> &'static str {
        "negate"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        // `equal`, `sign` and `flag` make the same change of these.
        let is_changed = matches!(here.binary(), Some((Eq | Ne, ..)))
            || matches!(here.unary(), Some((Sign::Not, _)))
            || here.truth().is_some();
        if here.is_condition() && !is_changed {
            make.reversed();
        }
    }
}

pub struct Border;

impl Transform for Border {
    fn name(&self) -> &'static str {
        "border"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        match here.binary() {
            Some((Lt, ..)) => make.operator(Le),
            Some((Le, ..)) => make.operator(Lt),
            Some((Gt, ..)) => make.operator(Ge),
            Some((Ge, ..)) => make.operator(Gt),
            _ => {}
        }
    }

    fn unseen(&self, _form: &str) -> &'static str {
        "both sides are never equal"
    }
}

pub struct Exact;

impl Transform for Exact {
    fn name(&self) -> &'static str {
        "exact"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        match here.binary() {
            Some((Lt | Gt, ..)) => make.operator(Ne),
            Some((Le | Ge, ..)) => make.operator(Eq),
            _ => {}
        }
    }
}

pub struct Equal;

impl Transform for Equal {
    fn name(&self) -> &'static str {
        "equal"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        match here.binary() {
            Some((Eq, ..)) => make.operator(Ne),
            Some((Ne, ..)) => make.operator(Eq),
            _ => {}
        }
    }
}

pub struct Logic;

impl Transform for Logic {
    fn name(&self) -> &'static str {
        "logic"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        match here.binary() {
            Some((And, ..)) => make.operator(Or),
            Some((Or, ..)) => make.operator(And),
            _ => {}
        }
    }
}

pub struct Side;

impl Transform for Side {
    fn name(&self) -> &'static str {
        "side"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        if let Some((And | Or, first, second)) = here.binary() {
            make.only(first);
            make.only(second);
        }
    }
}

pub struct Arithmetic;

impl Transform for Arithmetic {
    fn name(&self) -> &'static str {
        "arithmetic"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        match operator(here) {
            Some(Add) => make.operator(Sub),
            Some(Sub) => make.operator(Add),
            Some(Mul) => make.operator(Div),
            Some(Div | Rem) => make.operator(Mul),
            Some(WrapAdd) => make.operator(WrapSub),
            Some(WrapSub) => make.operator(WrapAdd),
            _ => {}
        }
    }
}

pub struct Plain;

impl Transform for Plain {
    fn name(&self) -> &'static str {
        "plain"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        if here.update().is_some() {
            make.store();
        }
    }
}

pub struct Bits;

impl Transform for Bits {
    fn name(&self) -> &'static str {
        "bits"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        match operator(here) {
            Some(BitAnd) => make.operator(BitOr),
            Some(BitOr | BitXor) => make.operator(BitAnd),
            Some(Shl) => make.operator(Shr),
            Some(Shr) => make.operator(Shl),
            _ => {}
        }
    }
}

/// The transform behind the kind `sign`.
pub struct Unsigned;

impl Transform for Unsigned {
    fn name(&self) -> &'static str {
        "sign"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        if let Some((_, operand)) = here.unary() {
            make.only(operand);
        }
    }
}

pub struct Range;

impl Transform for Range {
    fn name(&self) -> &'static str {
        "range"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        match here.binary() {
            Some((HalfOpen, ..)) => make.operator(Closed),
            Some((Closed, ..)) => make.operator(HalfOpen),
            _ => {}
        }
    }
}

pub struct Flag;

impl Transform for Flag {
    fn name(&self) -> &'static str {
        "flag"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        if let Some(value) = here.truth() {
            make.truth(!value);
        }
    }
}

pub struct OtherNumber;

impl Transform for OtherNumber {
    fn name(&self) -> &'static str {
        "number"
    }

    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        let others = match here.number() {
            Some(Number::Int(value)) => [value.checked_add(1), value.checked_sub(1), Some(0)]
                .map(|other| other.map(Number::Int)),
            Some(Number::Float(value)) => {
                [value + 1.0, value - 1.0, 0.0].map(|other| Some(Number::Float(other)))
            }
            None => return,
        };
        let [more, less, zero] = others;
        // One minus one is zero already.
        let zero = zero.filter(|zero| Some(*zero) != less && Some(*zero) != more);
        for number in [more, less, zero].into_iter().flatten() {
            if Some(number) != here.number() {
                make.number(number);
            }
        }
    }
}
