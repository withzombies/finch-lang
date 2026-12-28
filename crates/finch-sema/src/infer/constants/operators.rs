//! The operators and number conversions of a constant. They follow the rules
//! of a function body: integers use the kernel that the MIR interpreter uses,
//! and floats the operators of the machine. What would stop a program is an
//! error here.

use std::borrow::Cow;
use std::cmp::Ordering;

use finch_abi::arithmetic::Fault;

use crate::hir::{BinaryOp, ConstValue, NumericConversion, UnaryOp};
use crate::ty::{IntKind, Ty};

/// A few names that double each other would otherwise fill the memory. A text
/// that the source writes is as long as its file allows.
const MAX_JOINED_BYTES: usize = 1 << 20;

pub(super) enum Stop {
    /// A program would stop here instead of computing a value of this type.
    Trap(IntKind, String),
    /// Constants do not have this operation.
    Unsupported(Cow<'static, str>),
}

type Outcome = Result<ConstValue, Stop>;

const fn float(value: f64) -> ConstValue {
    ConstValue::FloatBits(value.to_bits())
}

/// The result of an operator, or its name and the numbers in it.
fn integer(
    kind: IntKind,
    result: Result<i128, Fault>,
    name: &str,
    written: impl FnOnce() -> String,
) -> Outcome {
    let reason = match result {
        Ok(value) => return Ok(ConstValue::Int { kind, value }),
        Err(Fault::DivisionByZero) => {
            format!("{name} by zero in constant expression: {}", written())
        }
        Err(Fault::NotANumber) => format!("`{kind}` cannot hold NaN"),
        Err(Fault::Overflow) => format!("{name} overflows `{kind}`: {}", written()),
    };
    Err(Stop::Trap(kind, reason))
}

pub(super) fn unary(op: UnaryOp, operand: &ConstValue) -> Outcome {
    match (op, operand) {
        (UnaryOp::Neg, &ConstValue::Int { kind, value }) => {
            integer(kind, kind.range().negate(value), "negation", || {
                format!("the result is {}", -value)
            })
        }
        (UnaryOp::Neg, ConstValue::FloatBits(bits)) => Ok(float(-f64::from_bits(*bits))),
        (UnaryOp::BitNot, &ConstValue::Int { kind, value }) => Ok(ConstValue::Int {
            kind,
            value: kind.range().complement(value),
        }),
        (UnaryOp::Not, ConstValue::Bool(value)) => Ok(ConstValue::Bool(!value)),
        _ => Err(Stop::Unsupported(
            "a constant cannot use this operator on this value; write the result".into(),
        )),
    }
}

/// Every operator except `==` and `!=`, which also compare lists, structs and
/// other values with parts, and `??`, which picks one side.
pub(super) fn binary(op: BinaryOp, left: ConstValue, right: &ConstValue) -> Outcome {
    let left = match left {
        ConstValue::String(text) if op == BinaryOp::Add => return join(text, right),
        other => other,
    };
    match (&left, right) {
        (&ConstValue::Int { kind, value: a }, &ConstValue::Int { value: b, .. }) => {
            integers(op, kind, a, b)
        }
        (ConstValue::FloatBits(a), ConstValue::FloatBits(b)) => {
            floats(op, f64::from_bits(*a), f64::from_bits(*b))
        }
        (ConstValue::Bool(a), ConstValue::Bool(b)) => match op {
            BinaryOp::And => Ok(ConstValue::Bool(*a && *b)),
            BinaryOp::Or => Ok(ConstValue::Bool(*a || *b)),
            _ => ordered(op, a, b),
        },
        (ConstValue::String(a), ConstValue::String(b)) => ordered(op, a, b),
        _ => Err(unsupported(op)),
    }
}

/// The text on the left grows, so a chain copies each of its parts once.
fn join(mut text: String, more: &ConstValue) -> Outcome {
    let ConstValue::String(more) = more else {
        return Err(unsupported(BinaryOp::Add));
    };
    let bytes = text.len().saturating_add(more.len());
    if bytes > MAX_JOINED_BYTES {
        let reason = format!(
            "a constant can join a text of at most {MAX_JOINED_BYTES} bytes, and this one has {bytes}; join it in a function"
        );
        return Err(Stop::Unsupported(reason.into()));
    }
    text.push_str(more);
    Ok(ConstValue::String(text))
}

/// `==` or `!=` of two values written as `Float64`, by IEEE 754.
pub(super) fn same_float(left: &ConstValue, right: &ConstValue) -> Option<bool> {
    match (left, right) {
        (ConstValue::FloatBits(a), ConstValue::FloatBits(b)) => {
            Some(f64::from_bits(*a) == f64::from_bits(*b))
        }
        _ => None,
    }
}

fn unsupported(op: BinaryOp) -> Stop {
    let advice = match op {
        BinaryOp::RangeHalfOpen | BinaryOp::RangeClosed => {
            "a constant cannot hold a range; keep its limits as two constants"
        }
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            "a constant can order only numbers, texts and Bools; compare these values in a function"
        }
        _ => "a constant cannot use this operator on these values; write the result",
    };
    Stop::Unsupported(advice.into())
}

fn ordered<T: PartialOrd>(op: BinaryOp, a: &T, b: &T) -> Outcome {
    // A NaN has no order, so every comparison with it is false.
    let order = a.partial_cmp(b);
    Ok(ConstValue::Bool(match op {
        BinaryOp::Lt => order == Some(Ordering::Less),
        BinaryOp::Le => order.is_some_and(Ordering::is_le),
        BinaryOp::Gt => order == Some(Ordering::Greater),
        BinaryOp::Ge => order.is_some_and(Ordering::is_ge),
        _ => return Err(unsupported(op)),
    }))
}

fn floats(op: BinaryOp, a: f64, b: f64) -> Outcome {
    Ok(float(match op {
        BinaryOp::Add => a + b,
        BinaryOp::Sub => a - b,
        BinaryOp::Mul => a * b,
        BinaryOp::Div => a / b,
        _ => return ordered(op, &a, &b),
    }))
}

fn integers(op: BinaryOp, kind: IntKind, a: i128, b: i128) -> Outcome {
    let range = kind.range();
    let (result, name) = match op {
        BinaryOp::Add => (range.add(a, b), "constant addition"),
        BinaryOp::Sub => (range.subtract(a, b), "constant subtraction"),
        BinaryOp::Mul => (range.multiply(a, b), "constant multiplication"),
        BinaryOp::Div => (range.divide(a, b), "division"),
        BinaryOp::Rem => (range.remainder(a, b), "remainder"),
        BinaryOp::WrapAdd => (Ok(range.wrapping_add(a, b)), ""),
        BinaryOp::WrapSub => (Ok(range.wrapping_subtract(a, b)), ""),
        BinaryOp::WrapMul => (Ok(range.wrapping_multiply(a, b)), ""),
        BinaryOp::BitAnd => (Ok(a & b), ""),
        BinaryOp::BitOr => (Ok(a | b), ""),
        BinaryOp::BitXor => (Ok(a ^ b), ""),
        BinaryOp::Shl => (Ok(range.shift_left(a, b)), ""),
        BinaryOp::Shr => (Ok(range.shift_right(a, b)), ""),
        _ => return ordered(op, &a, &b),
    };
    integer(kind, result, name, || {
        if op == BinaryOp::Rem && b != 0 {
            return format!("the quotient `{a} / {b}` is {}", -a);
        }
        let value = match op {
            BinaryOp::Add => a.checked_add(b),
            BinaryOp::Sub => a.checked_sub(b),
            BinaryOp::Mul => a.checked_mul(b),
            _ => a.checked_div(b),
        };
        let written = format!("`{a} {} {b}`", op.text());
        match value {
            Some(value) => format!("{written} is {value}"),
            // No value, or a product of two `UInt64` that is too long.
            None => written,
        }
    })
}

/// `Int8(value)` and its other forms.
pub(super) fn convert(mode: NumericConversion, value: &ConstValue, to: &Ty) -> Outcome {
    match (mode, value, to) {
        (NumericConversion::Checked, ConstValue::FloatBits(_), Ty::Float64) => Ok(value.clone()),
        // The nearest `Float64`, and the even one of two.
        (NumericConversion::Checked, ConstValue::Int { value, .. }, Ty::Float64) => {
            Ok(float(*value as f64))
        }
        (NumericConversion::Checked, ConstValue::FloatBits(bits), &Ty::Int(kind)) => {
            let value = f64::from_bits(*bits);
            let result = kind.range().from_float(value);
            integer(kind, result, "integer conversion", || {
                format!("the value is {value:?}")
            })
        }
        (NumericConversion::Checked, ConstValue::Bool(value), &Ty::Int(kind)) => {
            Ok(ConstValue::Int {
                kind,
                value: i128::from(*value),
            })
        }
        (NumericConversion::Checked, &ConstValue::Int { value, .. }, &Ty::Int(kind)) => integer(
            kind,
            kind.range().checked(value),
            "integer conversion",
            || format!("the value is {value}"),
        ),
        (NumericConversion::Truncating, &ConstValue::Int { value, .. }, &Ty::Int(kind)) => {
            Ok(ConstValue::Int {
                kind,
                value: kind.wrap_i128(value),
            })
        }
        (NumericConversion::Exact, &ConstValue::Int { value, .. }, Ty::Optional(inner)) => {
            match **inner {
                Ty::Int(kind) if kind.fits_i128(value) => {
                    Ok(ConstValue::OptionalSome(Box::new(ConstValue::Int {
                        kind,
                        value,
                    })))
                }
                _ => Ok(ConstValue::Nil),
            }
        }
        _ => Err(Stop::Unsupported(
            "a constant cannot make this conversion; write the result".into(),
        )),
    }
}
