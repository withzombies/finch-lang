//! One Finch activation. Slots are distinct from the heap objects they
//! refer to. Moving one name invalidates only that slot.
use finch_mir::{
    BlockId, ExitActionId, LocalDecl, LocalId, MirFunction, MirModule, MirType, Place, Projection,
    Span, Terminator, format_place, format_statement, format_terminator,
};
use std::collections::BTreeSet;

use crate::heap::Heap;
use crate::value::Value;
use crate::{Eval, Site, invalid, unsupported};

#[derive(Debug, Clone)]
enum Slot<T = Value> {
    Uninitialized,
    Live(T),
    Moved,
    Released,
    Dead,
}

impl<T> Slot<T> {
    fn read(&self) -> Result<&T, &'static str> {
        Err(match self {
            Self::Live(v) => return Ok(v),
            Self::Uninitialized => "uninitialized",
            Self::Moved => "moved",
            Self::Released => "released",
            Self::Dead => "dead",
        })
    }

    fn take(&mut self, release: bool) -> Result<T, &'static str> {
        self.read()?;
        let next = if release { Slot::Released } else { Slot::Moved };
        match std::mem::replace(self, next) {
            Slot::Live(value) => Ok(value),
            _ => Err("uninitialized"),
        }
    }
}

/// Record only an instruction address while tracing. Rendering millions
/// of MIR strings to keep the last few would dominate execution time.
pub(crate) struct Position<'m> {
    function: &'m MirFunction,
    bb: BlockId,
    pc: usize,
}

impl Position<'_> {
    pub fn site(&self, module: &MirModule) -> Site {
        let block = self.function.block(self.bb);
        let (span, instruction) = if let Some(stmt) = block.and_then(|b| b.statements.get(self.pc))
        {
            (stmt.span, format_statement(module, stmt))
        } else if let Some(term) = block.and_then(|b| b.terminator.as_ref()) {
            (term.span, format_terminator(module, term))
        } else {
            (self.function.span, "<missing instruction>".into())
        };
        Site {
            function: self.function.symbol.clone(),
            block: self.bb,
            instruction,
            span: if span == Span::DUMMY {
                self.function.span
            } else {
                span
            },
        }
    }
}

/// A weak slot starts empty. Every other one needs a write first.
fn first_slot(decl: &LocalDecl) -> Slot {
    if decl.is_weak {
        Slot::Live(Value::Weak(None))
    } else {
        Slot::Uninitialized
    }
}

pub(crate) struct Frame<'m> {
    pub function: &'m MirFunction,
    pub bb: BlockId,
    pub pc: usize,
    slots: Vec<Slot>,
    pub armed: BTreeSet<ExitActionId>,
    pub grant: bool,
    pub masked: bool,
    pub pending_error: Option<Value>,
}

impl<'m> Frame<'m> {
    pub fn new(function: &'m MirFunction, args: Vec<Value>, heap: &Heap<'m>) -> Eval<Self> {
        if function.params.len() != args.len() {
            return Err(invalid(format!(
                "{} expects {} arguments, got {}",
                function.symbol,
                function.params.len(),
                args.len()
            )));
        }
        if function
            .local_decl(LocalId::RETURN_PLACE)
            .is_none_or(|d| d.ty != function.return_ty)
        {
            return Err(invalid(format!(
                "wrong return slot for {}",
                function.symbol
            )));
        }
        let mut frame = Self {
            function,
            bb: BlockId::ENTRY,
            pc: 0,
            slots: function.locals.iter().map(first_slot).collect(),
            armed: BTreeSet::new(),
            grant: false,
            masked: function.is_exit_action,
            pending_error: None,
        };
        for (&id, value) in function.params.iter().zip(args) {
            if value.is_incomplete() {
                return Err(invalid(format!("argument {id} was taken before the call")));
            }
            frame.store(heap, &Place::local(id), value)?;
        }
        Ok(frame)
    }

    pub fn jump(&mut self, target: BlockId) -> Eval<()> {
        if self.function.block(target).is_none() {
            return Err(invalid(format!("unknown branch target {target}")));
        }
        self.bb = target;
        self.pc = 0;
        Ok(())
    }

    pub fn term(&self) -> Eval<&'m Terminator> {
        self.function
            .block(self.bb)
            .and_then(|b| b.terminator.as_ref())
            .ok_or_else(|| invalid(format!("missing terminator in {}", self.bb)))
    }

    pub fn position(&self) -> Position<'m> {
        Position {
            function: self.function,
            bb: self.bb,
            pc: self.pc,
        }
    }

    fn slot(&self, id: LocalId) -> Eval<&Slot> {
        self.slots
            .get(id.index())
            .ok_or_else(|| invalid(format!("unknown local {id}")))
    }

    fn slot_mut(&mut self, id: LocalId) -> Eval<&mut Slot> {
        self.slots
            .get_mut(id.index())
            .ok_or_else(|| invalid(format!("unknown local {id}")))
    }

    pub fn local(&self, id: LocalId) -> Eval<&Value> {
        self.slot(id)?
            .read()
            .map_err(|reason| invalid(format!("read of {reason} local {id}")))
    }

    pub fn take(&mut self, id: LocalId, release: bool) -> Eval<Value> {
        if self.borrows(id) {
            return Err(invalid(format!("cannot consume borrowed local {id}")));
        }
        self.slot_mut(id)?
            .take(release)
            .map_err(|reason| invalid(format!("read of {reason} local {id}")))
    }

    /// The slot reads a value that another owner keeps alive.
    fn borrows(&self, id: LocalId) -> bool {
        self.function.borrowed_params.contains(&id) || self.function.is_borrowed(id)
    }

    pub fn storage(&mut self, id: LocalId, live: bool) -> Eval<()> {
        if matches!(self.slot(id)?, Slot::Live(v) if v.has_refs()) && !self.borrows(id) {
            return Err(invalid(format!(
                "storage lifetime changed while {id} still holds a reference"
            )));
        }
        *self.slot_mut(id)? = if live {
            Slot::Uninitialized
        } else {
            Slot::Dead
        };
        Ok(())
    }

    /// Nothing may be left of what the function owned. The caller still has
    /// to hold what it lent, on every exit.
    pub fn check_exit(&self, heap: &Heap<'m>) -> Eval<()> {
        if self.masked && !self.function.is_exit_action {
            return Err(invalid("function exited with cancellation still masked"));
        }
        if !self.armed.is_empty() || self.grant {
            return Err(invalid(
                "function exited with an outstanding cleanup obligation",
            ));
        }
        for (i, slot) in self.slots.iter().enumerate() {
            let id = LocalId::new(i as u32);
            let Slot::Live(value) = slot else { continue };
            if self.function.params.contains(&id) && self.function.is_borrowed(id) {
                heap.check_alive(value)?;
            }
            if value.has_refs() && !self.borrows(id) {
                return Err(invalid(format!(
                    "function exited with a live reference in {id}"
                )));
            }
        }
        Ok(())
    }

    pub fn read<'a>(&'a self, heap: &'a Heap<'m>, place: &Place) -> Eval<&'a Value> {
        let mut value = self.local(place.local)?;
        for proj in &place.projections {
            value = match *proj {
                Projection::Field(_) if matches!(value, Value::Taken) => value,
                Projection::ClassField(i) => heap.field(value.id()?, i)?,
                Projection::Index(id) => heap.element(value, self.local(id)?.index()?)?,
                _ => {
                    let (fields, index) = inline_field(value, proj)?;
                    fields
                        .get(index)
                        .ok_or_else(|| invalid("field index out of bounds"))?
                }
            };
        }
        if let Value::Ref(id) | Value::Closure(_, Some(id)) = value {
            heap.data(*id)?;
        }
        Ok(value)
    }

    pub fn ty(&self, heap: &Heap<'m>, place: &Place) -> Eval<MirType> {
        heap.module
            .place_ty(self.function, place)
            .ok_or_else(|| invalid(format!("invalid place {}", format_place(place))))
    }

    pub fn store(&mut self, heap: &Heap<'m>, dest: &Place, value: Value) -> Eval<()> {
        if !dest.is_local() {
            return Err(invalid("expected local destination"));
        }
        let id = dest.local;
        let decl = self
            .function
            .local_decl(id)
            .ok_or_else(|| invalid(format!("unknown local {id}")))?;
        if !value.is_incomplete() {
            heap.expect(&decl.ty, &value)?;
        }
        let borrows = self.borrows(id);
        let slot = self.slot_mut(id)?;
        if matches!(slot, Slot::Live(v) if v.has_refs()) && !borrows {
            return Err(invalid(format!(
                "overwriting the live owner in {id} without moving or releasing it"
            )));
        }
        *slot = Slot::Live(value);
        Ok(())
    }

    pub fn write(&mut self, heap: &mut Heap<'m>, dest: &Place, value: Value) -> Eval<()> {
        if dest.is_local() {
            return self.store(heap, dest, value);
        }
        if !(value.is_incomplete() && dest.is_inline()) {
            heap.expect(&self.ty(heap, dest)?, &value)?;
        }
        if let Some(Projection::Index(index)) = dest.projections.last() {
            let parent = dest
                .parent()
                .ok_or_else(|| invalid("missing array receiver"))?;
            let at = self.local(*index)?.index()?;
            let array = self.read(heap, &parent)?.clone();
            let updated = heap.update(array, Some(at), value)?;
            *self.location(heap, &parent)? = updated;
            return Ok(());
        }
        // ARC elaboration stages an old field in a local and releases it
        // only after this write. Releasing it here would double-drop it.
        *self.location(heap, dest)? = value;
        Ok(())
    }

    /// The last reference projection chooses the allocation to mutate.
    /// Any remaining projections walk inline struct, tuple or enum fields.
    pub fn location<'a>(
        &'a mut self,
        heap: &'a mut Heap<'m>,
        place: &Place,
    ) -> Eval<&'a mut Value> {
        let mut steps = place.projections.iter().enumerate().rev();
        let object = steps.find_map(|(i, step)| match *step {
            Projection::ClassField(field) => Some((i, field)),
            _ => None,
        });
        let module = heap.module;
        let mut root = Place::local(place.local);
        let function = self.function;
        let (mut value, path) = if let Some((i, field)) = object {
            let prefix = Place {
                local: place.local,
                projections: place.projections[..i].to_vec(),
            };
            let id = self.read(heap, &prefix)?.id()?;
            root = prefix.class_field(field);
            (heap.field_mut(id, field)?, &place.projections[i + 1..])
        } else {
            let Slot::Live(value) = self.slot_mut(place.local)? else {
                return Err(invalid(format!(
                    "write through invalid local {}",
                    place.local
                )));
            };
            (value, &place.projections[..])
        };
        for proj in path {
            if matches!(proj, Projection::Index(_)) {
                return Err(unsupported(
                    "in-place write through a nested array projection",
                ));
            }
            if matches!(value, Value::Taken) {
                // The write fills one part. The others stay as they are.
                *value = module
                    .place_ty(function, &root)
                    .and_then(|ty| taken_parts(module, &ty))
                    .ok_or_else(|| invalid("write into a part of a value that was taken"))?;
            }
            root.projections.push(*proj);
            let (_, index) = inline_field(value, proj)?;
            let fields = match value {
                Value::Struct(_, fields) | Value::Tuple(fields) | Value::Enum(_, _, fields) => {
                    fields
                }
                _ => return Err(invalid("expected inline fields")),
            };
            value = fields
                .get_mut(index)
                .ok_or_else(|| invalid("field index out of bounds"))?;
        }
        Ok(value)
    }
}

/// A value whose parts were all taken.
fn taken_parts(module: &MirModule, ty: &MirType) -> Option<Value> {
    match ty {
        MirType::Struct(id) => {
            let fields = &module.struct_def(*id)?.fields;
            Some(Value::Struct(*id, vec![Value::Taken; fields.len()]))
        }
        MirType::Tuple(items) => Some(Value::Tuple(vec![Value::Taken; items.len()])),
        _ => None,
    }
}

fn inline_field<'a>(value: &'a Value, proj: &Projection) -> Eval<(&'a [Value], usize)> {
    match (value, proj) {
        (Value::Struct(_, fields) | Value::Tuple(fields), Projection::Field(i)) => Ok((fields, *i)),
        (Value::Enum(_, actual, fields), Projection::VariantPayload { tag, field }) => {
            if actual != tag {
                return Err(invalid(format!(
                    "access to inactive variant #{tag}, active tag is #{actual}"
                )));
            }
            Ok((fields, *field))
        }
        _ => Err(invalid(format!("invalid projection {proj:?}"))),
    }
}
/// Prove the actual slot transition on an allocation ID. The other name
/// must keep its identity regardless of which local is consumed first.
#[cfg(any(kani, test))]
fn check_two_slots(id: crate::value::Id, first: bool, release: bool, again: bool) {
    let mut aliases = [Slot::Live(id), Slot::Live(id)];
    let a = usize::from(first);
    let b = 1 - a;
    assert!(matches!(aliases[a].take(release), Ok(actual) if actual == id));
    assert!(aliases[a].read().is_err());
    assert!(aliases[a].take(again).is_err());
    assert_eq!(matches!(aliases[a], Slot::Released), release);
    assert_eq!(matches!(aliases[a], Slot::Moved), !release);
    assert!(matches!(aliases[b].read(), Ok(actual) if *actual == id));
    assert!(matches!(aliases[b].take(again), Ok(actual) if actual == id));
    assert!(aliases[a].read().is_err());
}

#[cfg(kani)]
#[kani::proof]
#[kani::unwind(4)]
fn proof_consuming_one_alias_preserves_the_other() {
    check_two_slots(
        crate::value::Id(kani::any()),
        kani::any(),
        kani::any(),
        kani::any(),
    );
}

#[test]
fn consumption_does_not_poison_an_alias() {
    for first in [false, true] {
        for release in [false, true] {
            for again in [false, true] {
                check_two_slots(crate::value::Id(7), first, release, again);
            }
        }
    }
}
