//! Cloning a Value copies MIR bits. Only an explicit retain (or a runtime
//! operation whose contract returns an owned copy) creates another claim.
use crate::number::Integer;
use crate::{Eval, invalid, trap};
use finch_mir::{EnumId, FuncId, MirType, StructId};

/// IDs increase monotonically. A stale handle can never alias a new object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Id(pub u64);

#[derive(Clone, Debug)]
pub(crate) enum Value {
    Void,
    Bool(bool),
    Int(Integer),
    Float(f64),
    Tuple(Vec<Value>),
    Struct(StructId, Vec<Value>),
    Enum(EnumId, u32, Vec<Value>),
    /// Strong reference to a class, string, array or boxed existential.
    Ref(Id),
    /// A typed, allocation-free empty buffer.
    Empty(MirType),
    Weak(Option<Id>),
    Function(FuncId),
    Closure(FuncId, Option<Id>),
    /// The following three values are different kinds of RawPtr. None of
    /// them can be converted to a host pointer.
    Null,
    Bytes(Option<Id>),
    Scope(u64),
    /// Left behind where a value was taken. It owns nothing. It can be copied
    /// as a part of its variable, but no other use of it is valid.
    Taken,
}

impl Value {
    pub fn int(value: i64) -> Self {
        Self::Int(Integer {
            value: value.into(),
            bits: 64,
            signed: true,
        })
    }

    pub fn word(value: u64) -> Self {
        Self::Int(Integer {
            value: value.into(),
            bits: 64,
            signed: false,
        })
    }

    pub fn byte(value: u8) -> Self {
        Self::Int(Integer {
            value: value.into(),
            bits: 8,
            signed: false,
        })
    }

    pub fn integer(&self) -> Eval<i128> {
        match self {
            Self::Int(i) => Ok(i.value),
            _ => Err(invalid("expected an integer")),
        }
    }

    pub fn signed_word(&self) -> Eval<i64> {
        match self {
            Self::Int(Integer {
                value,
                bits: 64,
                signed: true,
            }) => Ok(*value as i64),
            _ => Err(invalid("expected Int")),
        }
    }

    pub fn unsigned_word(&self) -> Eval<u64> {
        match self {
            Self::Int(Integer {
                value,
                bits: 64,
                signed: false,
            }) => Ok(*value as u64),
            _ => Err(invalid("expected UInt")),
        }
    }

    pub fn index(&self) -> Eval<usize> {
        let n = self.integer()?;
        usize::try_from(n).map_err(|_| trap(format!("index {n} is out of bounds")))
    }

    pub fn discriminant(&self) -> Eval<i128> {
        match self {
            Self::Bool(b) => Ok(i128::from(*b)),
            _ => self.integer(),
        }
    }

    pub fn id(&self) -> Eval<Id> {
        match self {
            Self::Ref(id) => Ok(*id),
            _ => Err(invalid("expected a live allocation")),
        }
    }

    pub fn identity(&self) -> Eval<Option<Id>> {
        match self {
            Self::Ref(id) => Ok(Some(*id)),
            Self::Empty(_) | Self::Null => Ok(None),
            Self::Bytes(id) => Ok(*id),
            _ => Err(invalid("expected a reference for identity comparison")),
        }
    }

    /// Only traverse inline values. A heap object's outgoing edges are
    /// visited separately, once, when that object's last owner releases it.
    pub fn visit_refs(&self, f: &mut impl FnMut(Id)) {
        match self {
            Self::Ref(id) | Self::Closure(_, Some(id)) => f(*id),
            Self::Tuple(fields) | Self::Struct(_, fields) | Self::Enum(_, _, fields) => {
                for field in fields {
                    field.visit_refs(f);
                }
            }
            _ => {}
        }
    }

    /// Was the value, or a part that it holds itself, taken?
    pub fn is_incomplete(&self) -> bool {
        match self {
            Self::Taken => true,
            Self::Tuple(fields) | Self::Struct(_, fields) | Self::Enum(_, _, fields) => {
                fields.iter().any(Self::is_incomplete)
            }
            _ => false,
        }
    }

    pub fn has_refs(&self) -> bool {
        let mut any = false;
        self.visit_refs(&mut |_| any = true);
        any
    }
}
