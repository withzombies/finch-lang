//! Integer bits are always interpreted at the declared Finch width. The
//! operators are those of the constant evaluator, `finch_abi::arithmetic`.
use crate::value::Value;
use crate::{Eval, invalid, trap};
use finch_abi::arithmetic::Fault;
use finch_abi::int_range::IntRange;
use finch_abi::traps;
use finch_mir::{BinaryOp, MirType, UnaryOp};

fn range(bits: u8, signed: bool) -> Eval<IntRange> {
    IntRange::new(bits, signed).ok_or_else(|| invalid(format!("invalid integer width {bits}")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Integer {
    pub value: i128,
    pub bits: u8,
    pub signed: bool,
}

impl Integer {
    pub fn ty(self) -> MirType {
        MirType::Int {
            bits: self.bits,
            signed: self.signed,
        }
    }

    /// Keep the low N bits, then extend the sign of the new value.
    fn cast(value: i128, bits: u8, signed: bool) -> Eval<Self> {
        Ok(Self {
            value: range(bits, signed)?.wrap(value),
            bits,
            signed,
        })
    }

    pub fn literal(value: i128, bits: u8, signed: bool) -> Eval<Self> {
        let int = Self::cast(value, bits, signed)?;
        if value != int.value {
            return Err(invalid(format!(
                "integer literal {value} does not fit {:?}",
                int.ty()
            )));
        }
        Ok(int)
    }

    /// The result of an operator, or its trap.
    fn checked(self, result: Result<i128, Fault>) -> Eval<Value> {
        match result {
            Ok(value) => Ok(Value::Int(Self { value, ..self })),
            Err(fault) => Err(trap(traps::message(fault.trap()))),
        }
    }

    fn binary(self, op: BinaryOp, rhs: Self) -> Eval<Value> {
        use BinaryOp::*;
        if (self.bits, self.signed) != (rhs.bits, rhs.signed) && !matches!(op, Shl | Shr) {
            return Err(invalid(format!("different integer types in {op:?}")));
        }
        let (a, b) = (self.value, rhs.value);
        let range = range(self.bits, self.signed)?;
        self.checked(match op {
            Add => range.add(a, b),
            Sub => range.subtract(a, b),
            Mul => range.multiply(a, b),
            Div => range.divide(a, b),
            Rem => range.remainder(a, b),
            WrapAdd => Ok(range.wrapping_add(a, b)),
            WrapSub => Ok(range.wrapping_subtract(a, b)),
            WrapMul => Ok(range.wrapping_multiply(a, b)),
            Shl => Ok(range.shift_left(a, b)),
            Shr => Ok(range.shift_right(a, b)),
            BitAnd => Ok(a & b),
            BitOr => Ok(a | b),
            BitXor => Ok(a ^ b),
            AddOverflows => return Ok(Value::Bool(range.add(a, b).is_err())),
            SubOverflows => return Ok(Value::Bool(range.subtract(a, b).is_err())),
            MulOverflows => return Ok(Value::Bool(range.multiply(a, b).is_err())),
            _ => return compare(op, a, b),
        })
    }
}

fn compare<T: PartialOrd>(op: BinaryOp, a: T, b: T) -> Eval<Value> {
    use BinaryOp::*;
    Ok(Value::Bool(match op {
        Eq => a == b,
        Ne => a != b,
        Lt => a < b,
        Le => a <= b,
        Gt => a > b,
        Ge => a >= b,
        _ => return Err(invalid(format!("invalid comparison {op:?}"))),
    }))
}

pub(crate) fn unary(op: UnaryOp, value: Value) -> Eval<Value> {
    use UnaryOp::*;
    use Value::*;
    match (op, value) {
        (Neg, Int(i)) => i.checked(range(i.bits, i.signed)?.negate(i.value)),
        (Neg, Float(f)) => Ok(Float(-f)),
        (Not, Bool(b)) => Ok(Bool(!b)),
        (BitNot, Int(i)) => i.checked(Ok(range(i.bits, i.signed)?.complement(i.value))),
        (IntCast { to_bits, to_signed }, v) => {
            Ok(Int(Integer::cast(v.discriminant()?, to_bits, to_signed)?))
        }
        (IntToFloat, Int(i)) => Ok(Float(i.value as f64)),
        (FloatToInt { to_signed }, Float(f)) => {
            // MIR converts to i64/u64 before narrowing. Source-level range
            // guards precede the cast when an exact conversion is required.
            let word = Integer {
                value: 0,
                bits: 64,
                signed: to_signed,
            };
            word.checked(range(64, to_signed)?.from_float(f))
        }
        (FloatToBits, Float(f)) => Ok(Int(Integer::cast(f.to_bits().into(), 64, false)?)),
        (BitsToFloat, Int(i)) if i.bits == 64 => Ok(Float(f64::from_bits(i.value as u64))),
        _ => Err(invalid(format!("invalid operand for {op:?}"))),
    }
}

pub(crate) fn binary(op: BinaryOp, a: Value, b: Value) -> Eval<Value> {
    use BinaryOp::*;
    use Value::*;
    match (a, b) {
        (Int(a), Int(b)) => a.binary(op, b),
        (Float(a), Float(b)) => match op {
            FAdd => Ok(Float(a + b)),
            FSub => Ok(Float(a - b)),
            FMul => Ok(Float(a * b)),
            FDiv => Ok(Float(a / b)),
            _ => compare(op, a, b),
        },
        (Bool(a), Bool(b)) => match op {
            BitAnd => Ok(Bool(a & b)),
            BitOr => Ok(Bool(a | b)),
            BitXor => Ok(Bool(a ^ b)),
            _ => compare(op, a, b),
        },
        (a, b) if matches!(op, Eq | Ne) => {
            let same = a.identity()? == b.identity()?;
            Ok(Bool(same == (op == Eq)))
        }
        _ => Err(invalid(format!("invalid operands for {op:?}"))),
    }
}
