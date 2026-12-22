//! Each buffer stores its full MIR type. Arrays and sets store one value
//! per item. Dictionaries alternate keys and values in a single allocation.
//! Keys and values therefore traverse the same snapshot in the same order.
use super::{Buffer, Data, Heap, Id, MAX_VALUES, MirType, Value};
use crate::{Eval, invalid, limit, trap};

impl Heap<'_> {
    pub fn array(&mut self, ty: MirType, items: Vec<Value>) -> Eval<Value> {
        if items.is_empty() {
            return Ok(Value::Empty(MirType::Array(Box::new(ty))));
        }
        for item in &items {
            self.expect(&ty, item)?;
        }
        self.alloc(Data::Buffer(Buffer {
            ty: MirType::Array(Box::new(ty)),
            items,
            hashes: vec![],
        }))
    }

    pub fn items(&self, value: &Value) -> Eval<&[Value]> {
        if matches!(value, Value::Empty(MirType::Array(_))) {
            return Ok(&[]);
        }
        match self.data(value.id()?)? {
            Data::Buffer(Buffer {
                ty: MirType::Array(_),
                items,
                ..
            }) => Ok(items),
            _ => Err(invalid("expected an array buffer")),
        }
    }

    pub fn element(&self, array: &Value, index: usize) -> Eval<&Value> {
        let items = self.items(array)?;
        items.get(index).ok_or_else(|| {
            trap(format!(
                "index {index} is out of bounds for array of length {}",
                items.len()
            ))
        })
    }

    pub fn unique(&self, value: &Value) -> Eval<bool> {
        match value {
            Value::Ref(id) => Ok(self.object(*id)?.strong == 1),
            Value::Empty(_) => Ok(false),
            _ => Err(invalid("uniqueness check requires a reference")),
        }
    }

    /// Consume a receiver. Copying the buffer takes one new claim on each
    /// element, so existing snapshots keep their old contents and lifetimes.
    pub(super) fn writable(&mut self, buffer: Value) -> Eval<Id> {
        if let Value::Empty(ty @ (MirType::Array(_) | MirType::Dict(..) | MirType::Set(_))) = buffer
        {
            return self
                .alloc(Data::Buffer(Buffer {
                    ty,
                    items: vec![],
                    hashes: vec![],
                }))?
                .id();
        }
        let id = buffer.id()?;
        let obj = self.object(id)?;
        let Data::Buffer(buffer) = &obj.data else {
            return Err(invalid("mutation requires a collection buffer"));
        };
        if obj.strong == 1 {
            return Ok(id);
        }
        let copy = buffer.clone();
        for item in &copy.items {
            self.retain(item)?;
        }
        self.decrement(id)?;
        self.alloc(Data::Buffer(copy))?.id()
    }

    pub(super) fn grow(&mut self, count: usize) -> Eval<()> {
        self.values = super::budget::charged(self.values, count, MAX_VALUES)
            .ok_or_else(|| limit("collection storage limit reached"))?;
        Ok(())
    }

    /// The value argument to array push/set is borrowed. Set installs the
    /// replacement before retiring the old element, even for self-assignment.
    pub fn update(&mut self, array: Value, at: Option<usize>, value: Value) -> Eval<Value> {
        if let Some(index) = at {
            self.element(&array, index)?;
        }
        let id = self.writable(array)?;
        let Data::Buffer(Buffer {
            ty: MirType::Array(ty),
            ..
        }) = self.data(id)?
        else {
            return Err(invalid("invalid array"));
        };
        self.expect(ty, &value)?;
        self.retain(&value)?;
        if at.is_none() {
            self.grow(1)?;
        }
        let items = &mut self.buffer_mut(id)?.items;
        if let Some(index) = at {
            let slot = items
                .get_mut(index)
                .ok_or_else(|| trap("array index out of bounds"))?;
            let old = std::mem::replace(slot, value);
            self.release(&old)?;
        } else {
            items.push(value);
        }
        Ok(Value::Ref(id))
    }

    /// Append, then move the new element to its clamped position.
    pub fn insert(&mut self, array: Value, at: i64, value: Value) -> Eval<Value> {
        let len = self.items(&array)?.len();
        let at = usize::try_from(at).map_or(0, |at| at.min(len));
        let array = self.update(array, None, value)?;
        self.buffer_mut(array.id()?)?.items[at..].rotate_right(1);
        Ok(array)
    }

    /// An index outside the array leaves it unchanged.
    pub fn take_out(&mut self, array: Value, at: i64) -> Eval<Value> {
        let len = self.items(&array)?.len();
        let Some(at) = usize::try_from(at).ok().filter(|&at| at < len) else {
            return Ok(array);
        };
        let id = self.writable(array)?;
        let removed = self.buffer_mut(id)?.items.remove(at);
        self.values -= 1;
        self.release(&removed)?;
        Ok(Value::Ref(id))
    }

    pub(super) fn buffer_mut(&mut self, id: Id) -> Eval<&mut Buffer> {
        match &mut self.object_mut(id)?.data {
            Data::Buffer(buffer) => Ok(buffer),
            _ => Err(invalid("expected a collection")),
        }
    }
}
