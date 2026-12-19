//! Dictionary and set lookups. Builtin keys use an independent linear
//! search. For other keys, suspend the operation and execute the compiler's
//! hash and equality thunks on ordinary Finch frames before mutating anything.
use super::{Data, Heap, MirType, Value};
use crate::{Eval, invalid, unsupported};
use finch_abi::symbols::*;
use finch_mir::FuncId;

impl Heap<'_> {
    fn table<'a>(&'a self, value: &'a Value, dict: bool) -> Eval<Table<'a>> {
        let (ty, data, hashes): (_, &[Value], &[u64]) = match value {
            Value::Empty(ty) => (ty, &[], &[]),
            Value::Ref(id) => {
                let Data::Buffer(buffer) = self.data(*id)? else {
                    return Err(invalid("expected a table buffer"));
                };
                (&buffer.ty, &buffer.items, &buffer.hashes)
            }
            _ => return Err(invalid("expected a table buffer")),
        };
        let (key, item) = match ty {
            MirType::Dict(k, v) if dict && data.len().is_multiple_of(2) => {
                (k.as_ref(), Some(v.as_ref()))
            }
            MirType::Set(k) if !dict => (k.as_ref(), None),
            _ => return Err(invalid("wrong table type")),
        };
        Ok(Table {
            key,
            item,
            data,
            hashes,
        })
    }

    pub fn table_len(&self, collection: &Value, dict: bool) -> Eval<Value> {
        let t = self.table(collection, dict)?;
        Ok(Value::int((t.data.len() / t.stride()) as i64))
    }

    pub fn set_operation(&mut self, name: &str, a: &Value, b: &Value) -> Eval<Value> {
        let left = self.table(a, false)?;
        let right = self.table(b, false)?;
        if left.key != right.key {
            return Err(invalid("different set element types"));
        }
        if self.module.key_callbacks.contains_key(left.key) {
            return Err(unsupported("set algebra with user-defined keys"));
        }
        let mut result = Vec::new();
        for v in left.data {
            let present = right.find(self, v)?.is_some();
            let keep = match name {
                "rt_set_is_subset" if !present => return Ok(Value::Bool(false)),
                "rt_set_is_disjoint" if present => return Ok(Value::Bool(false)),
                "rt_set_union" => true,
                "rt_set_intersection" => present,
                "rt_set_subtracting" | "rt_set_symmetric_difference" => !present,
                _ => false,
            };
            if keep {
                result.push(v.clone());
            }
        }
        if matches!(name, "rt_set_is_subset" | "rt_set_is_disjoint") {
            return Ok(Value::Bool(true));
        }
        if matches!(name, "rt_set_union" | "rt_set_symmetric_difference") {
            for v in right.data {
                if left.find(self, v)?.is_none() {
                    result.push(v.clone());
                }
            }
        }
        let ty = MirType::Set(Box::new(left.key.clone()));
        if result.is_empty() {
            return Ok(Value::Empty(ty));
        }
        for v in &result {
            self.retain(v)?;
        }
        self.alloc(Data::Buffer(super::Buffer {
            ty,
            items: result,
            hashes: vec![],
        }))
    }

    pub fn snapshot(&mut self, collection: &Value, dict: bool, values: bool) -> Eval<Value> {
        let table = self.table(collection, dict)?;
        let ty = if values {
            table.item.ok_or_else(|| invalid("no values in a set"))?
        } else {
            table.key
        }
        .clone();
        let items: Vec<_> = table
            .data
            .iter()
            .skip(usize::from(values))
            .step_by(table.stride())
            .cloned()
            .collect();
        for v in &items {
            self.retain(v)?;
        }
        self.array(ty, items)
    }
}

struct Table<'a> {
    key: &'a MirType,
    item: Option<&'a MirType>,
    data: &'a [Value],
    hashes: &'a [u64],
}

impl Table<'_> {
    fn stride(&self) -> usize {
        if self.item.is_some() { 2 } else { 1 }
    }

    /// A linear scan makes this an independent oracle for the native hash
    /// table. Compare string contents, never allocation identity.
    fn find(&self, heap: &Heap<'_>, key: &Value) -> Eval<Option<usize>> {
        let step = self.stride();
        for (offset, other) in self.data.iter().enumerate().step_by(step) {
            let equal = match (key, other) {
                (Value::Int(a), Value::Int(b)) => a == b,
                (Value::Bool(a), Value::Bool(b)) => a == b,
                (a, b) if *self.key == MirType::String => heap.string(a)? == heap.string(b)?,
                _ => return Err(invalid("invalid dictionary or set key")),
            };
            if equal {
                return Ok(Some(offset));
            }
        }
        Ok(None)
    }
}
enum Action {
    Get(MirType),
    Contains,
    Insert(Option<Value>),
    Remove,
}

pub(crate) struct Lookup {
    collection: Value,
    key: Value,
    dict: bool,
    action: Action,
}

pub(crate) enum LookupStep {
    Done(Value),
    Call(Box<Probe>, FuncId, Vec<Value>),
}

impl Lookup {
    pub fn parse(name: &str, args: &[Value], dest: Option<&MirType>) -> Eval<Option<Self>> {
        let [collection, key, rest @ ..] = args else {
            return Ok(None);
        };
        let (dict, action) = match (name, rest) {
            (RT_DICT_GET, []) => (
                true,
                Action::Get(
                    dest.ok_or_else(|| invalid("missing dictionary result type"))?
                        .clone(),
                ),
            ),
            (RT_SET_CONTAINS, []) => (false, Action::Contains),
            (RT_DICT_INSERT, [value] | [value, Value::Null]) => {
                (true, Action::Insert(Some(value.clone())))
            }
            (RT_SET_INSERT, [] | [Value::Null]) => (false, Action::Insert(None)),
            (RT_DICT_REMOVE | RT_SET_REMOVE, []) => (name == RT_DICT_REMOVE, Action::Remove),
            _ => return Ok(None),
        };
        Ok(Some(Self {
            collection: collection.clone(),
            key: key.clone(),
            dict,
            action,
        }))
    }

    pub fn start(self, heap: &mut Heap<'_>) -> Eval<LookupStep> {
        let table = heap.table(&self.collection, self.dict)?;
        heap.expect(table.key, &self.key)?;
        if let (Action::Insert(Some(v)), Some(ty)) = (&self.action, table.item) {
            heap.expect(ty, v)?;
        }
        if table.data.is_empty() && !matches!(self.action, Action::Insert(_)) {
            return self.finish(heap, None, None);
        }
        if let Some(&(hash, equals)) = heap.module.key_callbacks.get(table.key) {
            let f = heap
                .module
                .function(hash)
                .ok_or_else(|| invalid("missing hash function"))?;
            let empty = f
                .params
                .first()
                .and_then(|&p| f.local_decl(p))
                .is_some_and(|d| d.ty == MirType::RawPtr);
            let probe = Box::new(Probe {
                lookup: self,
                equals,
                empty,
                hash: None,
                index: 0,
            });
            // Deterministic per-run seeds. Native table order is unspecified.
            let args = vec![
                probe.slot(&probe.lookup.key),
                Value::word(1),
                Value::word(2),
            ];
            return Ok(LookupStep::Call(probe, hash, args));
        }
        if !matches!(
            table.key,
            MirType::Int { .. } | MirType::String | MirType::Bool
        ) {
            return Err(unsupported("missing key callbacks for dictionary or set"));
        }
        let position = table.find(heap, &self.key)?;
        self.finish(heap, position, None)
    }

    /// Position is the offset of the key in the flat buffer. An empty
    /// optional stored at that offset still counts as a successful lookup.
    fn finish(
        self,
        heap: &mut Heap<'_>,
        position: Option<usize>,
        hash: Option<u64>,
    ) -> Eval<LookupStep> {
        let stride = if self.dict { 2 } else { 1 };
        let buffer = self.collection;
        let result = match (self.action, position) {
            (Action::Get(ty), None) => heap.variant(&ty, 0, vec![])?,
            (Action::Get(ty), Some(i)) => {
                let value = heap.table(&buffer, true)?.data[i + 1].clone();
                heap.retain(&value)?;
                heap.variant(&ty, 1, vec![value])?
            }
            (Action::Contains, pos) => Value::Bool(pos.is_some()),
            (Action::Remove, None) | (Action::Insert(None), Some(_)) => buffer,
            (Action::Remove, Some(i)) => {
                let id = heap.writable(buffer)?;
                let table = heap.buffer_mut(id)?;
                if hash.is_some() {
                    table.hashes.remove(i / stride);
                }
                let removed: Vec<_> = table.items.drain(i..i + stride).collect();
                heap.values -= stride;
                for value in removed {
                    heap.release(&value)?;
                }
                Value::Ref(id)
            }
            (Action::Insert(Some(v)), Some(i)) => {
                let id = heap.writable(buffer)?;
                heap.retain(&v)?;
                let old = std::mem::replace(&mut heap.buffer_mut(id)?.items[i + 1], v);
                heap.release(&old)?;
                Value::Ref(id)
            }
            (Action::Insert(value), None) => {
                let id = heap.writable(buffer)?;
                heap.grow(stride)?;
                heap.retain(&self.key)?;
                if let Some(v) = &value {
                    heap.retain(v)?;
                }
                let table = heap.buffer_mut(id)?;
                table.items.push(self.key);
                table.items.extend(value);
                table.hashes.extend(hash);
                Value::Ref(id)
            }
        };
        Ok(LookupStep::Done(result))
    }
}

/// The first callback computes a hash. Each later one compares a candidate
/// with that hash. Nested accesses in the user's code get separate probes.
pub(crate) struct Probe {
    lookup: Lookup,
    equals: FuncId,
    empty: bool,
    hash: Option<u64>,
    index: usize,
}

impl Probe {
    fn slot(&self, key: &Value) -> Value {
        if self.empty {
            Value::Null
        } else {
            Value::Tuple(vec![key.clone()])
        }
    }

    pub fn resume(mut self: Box<Self>, heap: &mut Heap<'_>, value: Value) -> Eval<LookupStep> {
        let table = heap.table(&self.lookup.collection, self.lookup.dict)?;
        let stride = table.stride();
        if table.hashes.len() != table.data.len() / stride {
            return Err(invalid("inconsistent key hash count"));
        }
        let hash = match (self.hash, value) {
            (None, Value::Int(n)) if n.bits == 64 && !n.signed => {
                self.hash = Some(n.value as u64);
                n.value as u64
            }
            (Some(hash), Value::Bool(false)) => {
                self.index += 1;
                hash
            }
            (Some(_), Value::Bool(true)) => {
                return self
                    .lookup
                    .finish(heap, Some(self.index * stride), self.hash);
            }
            _ => return Err(invalid("invalid key callback result")),
        };
        while let Some(&candidate) = table.hashes.get(self.index) {
            if candidate == hash {
                let args = vec![
                    self.slot(&table.data[self.index * stride]),
                    self.slot(&self.lookup.key),
                ];
                let equals = self.equals;
                return Ok(LookupStep::Call(self, equals, args));
            }
            self.index += 1;
        }
        self.lookup.finish(heap, None, Some(hash))
    }
}
