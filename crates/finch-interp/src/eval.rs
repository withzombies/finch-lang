//! MIR statements and expressions. Calls and other terminators live in
//! machine.rs, so no Finch call consumes a Rust stack frame.
use crate::frame::Frame;
use crate::heap::Heap;
use crate::number::{self, Integer};
use crate::value::Value;
use crate::{Eval, invalid, unsupported};
use finch_mir::{AggregateKind, MirConst, MirType, Operand, Rvalue, StatementKind};

impl<'m> Heap<'m> {
    fn constant(&mut self, c: &MirConst) -> Eval<Value> {
        Ok(match c {
            MirConst::Void => Value::Void,
            MirConst::Bool(b) => Value::Bool(*b),
            MirConst::Int {
                value,
                bits,
                signed,
            } => Value::Int(Integer::literal(*value, *bits, *signed)?),
            MirConst::Float64(bits) => Value::Float(f64::from_bits(*bits)),
            MirConst::String(s) => self.literal(s)?,
            MirConst::Returns(_) => Value::Bool(false),
            MirConst::IsMade(maker) => Value::Bool(self.constant_made_by(*maker).is_some()),
            MirConst::Made(maker, _) => self
                .constant_made_by(*maker)
                .ok_or_else(|| invalid("a constant is read before it is made"))?
                .clone(),
            MirConst::NullPtr => Value::Null,
            MirConst::FnPtr(id) => Value::Function(*id),
            MirConst::PackedFiles(symbol) => {
                return Err(unsupported(format!("packed files {symbol}")));
            }
            MirConst::EmptyBuffer(
                ty @ (MirType::String | MirType::Array(_) | MirType::Dict(..) | MirType::Set(_)),
            ) => Value::Empty(ty.clone()),
            MirConst::EmptyBuffer(_) => {
                return Err(invalid("empty buffer constant must have a buffer type"));
            }
        })
    }

    pub fn operand(&mut self, frame: &mut Frame<'m>, operand: &Operand) -> Eval<Value> {
        match operand {
            Operand::Const(c) => self.constant(c),
            Operand::Move(p) if p.is_local() => frame.take(p.local, false),
            Operand::Move(p) | Operand::Copy(p) => {
                let value = frame.read(self, p)?.clone();
                // Native array_get returns an owned copy. Every other Copy
                // is a bit copy with ownership governed by explicit RcInc.
                if p.is_array_element() {
                    self.retain(&value)?;
                }
                Ok(value)
            }
        }
    }

    pub fn operands(&mut self, frame: &mut Frame<'m>, args: &[Operand]) -> Eval<Vec<Value>> {
        args.iter().map(|op| self.operand(frame, op)).collect()
    }

    fn eval(&mut self, frame: &mut Frame<'m>, rv: &Rvalue, dest: &finch_mir::Place) -> Eval<Value> {
        match rv {
            Rvalue::Use(operand) => self.operand(frame, operand),
            Rvalue::UnaryOp { op, operand } => number::unary(*op, self.operand(frame, operand)?),
            Rvalue::BinaryOp { op, lhs, rhs } => {
                let left = self.operand(frame, lhs)?;
                let right = self.operand(frame, rhs)?;
                number::binary(*op, left, right)
            }
            Rvalue::Aggregate { kind, operands } => {
                let values = self.operands(frame, operands)?;
                match kind {
                    AggregateKind::Tuple => Ok(Value::Tuple(values)),
                    AggregateKind::Struct(id) => {
                        let def = self
                            .module
                            .struct_def(*id)
                            .ok_or_else(|| invalid("unknown struct"))?;
                        if def.fields.len() != values.len() {
                            return Err(invalid("wrong struct field count"));
                        }
                        for (field, value) in def.fields.iter().zip(&values) {
                            self.expect(&field.ty, value)?;
                        }
                        Ok(Value::Struct(*id, values))
                    }
                    AggregateKind::Enum { enum_id, tag } => {
                        self.variant(&MirType::Enum(*enum_id), *tag, values)
                    }
                    AggregateKind::Array(ty) => self.array(ty.clone(), values),
                }
            }
            Rvalue::AllocClass { class_id, fields } => {
                let values = self.operands(frame, fields)?;
                self.class(*class_id, values)
            }
            Rvalue::AllocClosure { func, captures } => {
                let callee = self
                    .module
                    .function(*func)
                    .ok_or_else(|| invalid("unknown closure function"))?;
                let env = callee
                    .params
                    .first()
                    .and_then(|&p| callee.local_decl(p))
                    .ok_or_else(|| invalid("missing closure environment parameter"))?;
                let captures = self.operands(frame, captures)?;
                let handle = match env.ty {
                    MirType::RawPtr if captures.is_empty() => None,
                    MirType::Class(id) => Some(self.class(id, captures)?.id()?),
                    _ => return Err(invalid("invalid closure environment")),
                };
                Ok(Value::Closure(*func, handle))
            }
            Rvalue::Discriminant(p) => match frame.read(self, p)? {
                Value::Enum(_, tag, _) => {
                    let MirType::Int { bits, signed } = frame.ty(self, dest)? else {
                        return Err(invalid("discriminant requires an integer destination"));
                    };
                    Ok(Value::Int(Integer::literal((*tag).into(), bits, signed)?))
                }
                _ => Err(invalid("discriminant requires an enum")),
            },
            Rvalue::IsUnique(p) => Ok(Value::Bool(self.unique(frame.read(self, p)?)?)),
            Rvalue::SameBuffer(a, b) => {
                let lhs = frame.read(self, a)?.identity()?;
                let rhs = frame.read(self, b)?.identity()?;
                Ok(Value::Bool(lhs == rhs))
            }
            Rvalue::BoxExistential { operand, witness } => {
                let value = self.operand(frame, operand)?;
                self.boxed(*witness, value)
            }
            Rvalue::Take(p) => {
                if p.is_local() || !p.is_held() {
                    return Err(invalid("only a part of a local can be taken"));
                }
                Ok(std::mem::replace(frame.location(self, p)?, Value::Taken))
            }
            Rvalue::WeakLoad(p) => {
                let ty = frame.ty(self, p)?;
                let weak = frame.read(self, p)?.clone();
                let strong = self.upgrade(&weak)?;
                self.variant(&ty, strong.is_some().into(), strong.into_iter().collect())
            }
        }
    }

    pub fn statement(&mut self, frame: &mut Frame<'m>, stmt: &StatementKind) -> Eval<()> {
        use StatementKind::*;
        match stmt {
            Assign { dest, value } => {
                let value = match value {
                    // The array keeps an element alive for a borrower.
                    Rvalue::Use(Operand::Copy(from))
                        if dest
                            .whole()
                            .is_some_and(|id| frame.function.is_borrowed(id)) =>
                    {
                        frame.read(self, from)?.clone()
                    }
                    _ => self.eval(frame, value, dest)?,
                };
                frame.write(self, dest, value)?;
            }
            WeakStore { dest, value } => {
                let strong = self.operand(frame, value)?;
                self.expect(&frame.ty(self, dest)?, &strong)?;
                let weak = self.downgrade(&strong)?;
                let slot = frame.location(self, dest)?;
                if !matches!(slot, Value::Weak(_)) {
                    return Err(invalid("weak store into strong storage"));
                }
                *slot = weak;
                self.release(&strong)?;
            }
            WeakClear(dest) => {
                let slot = frame.location(self, dest)?;
                if !matches!(slot, Value::Weak(_)) {
                    return Err(invalid("weak clear of strong storage"));
                }
                *slot = Value::Weak(None);
            }
            RcInc(p) => {
                let value = frame.read(self, p)?.clone();
                self.retain(&value)?;
            }
            RcDec { place, .. } => {
                let value = if place.is_local() {
                    frame.take(place.local, true)?
                } else {
                    frame.read(self, place)?.clone()
                };
                self.release(&value)?;
            }
            StorageLive(id) => frame.storage(*id, true)?,
            StorageDead(id) => frame.storage(*id, false)?,
            ArmExitAction(id) => {
                if !frame.armed.insert(*id) {
                    return Err(invalid(format!("cleanup {id} already armed")));
                }
                frame.grant = false;
            }
            ConsumeExitAction(id) => {
                if !frame.armed.remove(id) {
                    return Err(invalid(format!("cleanup {id} was not armed")));
                }
            }
            SetCancelMask(mask) | SetKeyCallback(mask) => frame.masked = *mask,
            Vacated(_) | Filled(_) => {}
            PollCheck => {
                if frame.grant {
                    return Err(invalid("poll before arming mandatory cleanup"));
                }
            }
            FlushSuspects => self.collect()?,
            MakeShared(_) | MakeSharedLeaves(_) => {
                return Err(unsupported("cross-task publication"));
            }
        }
        Ok(())
    }
}
