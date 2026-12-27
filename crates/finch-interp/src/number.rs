//! Integer bits are always interpreted at the declared Finch width. A wide
//! intermediate lets the interpreter check overflow independently of the host
//! build's overflow settings. Even UInt64 multiplication fits in 128 raw bits.
use crate::value::Value;
use crate::{Eval, invalid, trap};
use finch_abi::traps;
use finch_mir::{BinaryOp, MirType, UnaryOp};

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
        if !matches!(bits, 8 | 16 | 32 | 64) {
            return Err(invalid(format!("invalid integer width {bits}")));
        }
        let shift = 128 - bits;
        let value = if signed {
            (value << shift) >> shift
        } else {
            value & ((1_i128 << bits) - 1)
        };
        Ok(Self {
            value,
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

    fn checked(self, value: i128) -> Eval<Value> {
        let result = Self::cast(value, self.bits, self.signed)?;
        if result.value != value {
            return Err(trap(traps::message(traps::OVERFLOW)));
        }
        Ok(Value::Int(result))
    }

    fn overflows(self, value: Option<i128>) -> Eval<Value> {
        let fits = match value {
            Some(value) => Self::cast(value, self.bits, self.signed)?.value == value,
            None => false,
        };
        Ok(Value::Bool(!fits))
    }

    fn wrapping(self, value: i128) -> Eval<Value> {
        Ok(Value::Int(Self::cast(value, self.bits, self.signed)?))
    }

    fn binary(self, op: BinaryOp, rhs: Self) -> Eval<Value> {
        use BinaryOp::*;
        if (self.bits, self.signed) != (rhs.bits, rhs.signed) && !matches!(op, Shl | Shr) {
            return Err(invalid(format!("different integer types in {op:?}")));
        }
        let (a, b) = (self.value, rhs.value);
        match op {
            Add => self.checked(a + b),
            Sub => self.checked(a - b),
            Mul => self.checked(
                a.checked_mul(b)
                    .ok_or_else(|| trap(traps::message(traps::OVERFLOW)))?,
            ),
            Div | Rem => {
                if b == 0 {
                    return Err(trap(traps::message(traps::DIVISION_BY_ZERO)));
                }
                if self.signed && a == -(1_i128 << (self.bits - 1)) && b == -1 {
                    return Err(trap(traps::message(traps::OVERFLOW)));
                }
                self.checked(if op == Div { a / b } else { a % b })
            }
            WrapAdd => self.wrapping(a + b),
            WrapSub => self.wrapping(a - b),
            WrapMul => self.wrapping(a.wrapping_mul(b)),
            AddOverflows => self.overflows(Some(a + b)),
            SubOverflows => self.overflows(Some(a - b)),
            MulOverflows => self.overflows(a.checked_mul(b)),
            Shl | Shr => {
                let shift = (b as u32) & u32::from(self.bits - 1);
                self.wrapping(if op == Shl { a << shift } else { a >> shift })
            }
            BitAnd => self.wrapping(a & b),
            BitOr => self.wrapping(a | b),
            BitXor => self.wrapping(a ^ b),
            _ => compare(op, a, b),
        }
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
        (Neg, Int(i)) => i.checked(-i.value),
        (Neg, Float(f)) => Ok(Float(-f)),
        (Not, Bool(b)) => Ok(Bool(!b)),
        (BitNot, Int(i)) => i.wrapping(!i.value),
        (IntCast { to_bits, to_signed }, v) => {
            Ok(Int(Integer::cast(v.discriminant()?, to_bits, to_signed)?))
        }
        (IntToFloat, Int(i)) => Ok(Float(i.value as f64)),
        (FloatToInt { to_signed }, Float(f)) => {
            // MIR converts to i64/u64 before narrowing. Source-level range
            // guards precede the cast when an exact conversion is required.
            let n = f.trunc();
            let width = 1_i128 << if to_signed { 63 } else { 64 };
            let min = if to_signed { -width } else { 0 };
            // The native conversion names NaN and a number out of range
            // differently.
            if n.is_nan() {
                return Err(trap(traps::message(traps::CONVERSION)));
            }
            if n < min as f64 || n >= width as f64 {
                return Err(trap(traps::message(traps::OVERFLOW)));
            }
            Ok(Int(Integer::cast(n as i128, 64, to_signed)?))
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
