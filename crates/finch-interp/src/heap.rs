//! Simulated ARC. There are no Rc/Arc references between objects on the
//! Rust side. A missing retain must be visible to the interpreter even if
//! the host could have kept the object alive.
pub(crate) mod budget;
mod collections;
mod keys;
pub(crate) use keys::{Lookup, LookupStep, Probe};

use finch_mir::{
    ClassId, ClassKind, FuncId, MirModule, MirType, OPT_NONE_TAG, OPT_SOME_TAG, OpaqueId,
    WitnessTableId, format_type,
};
use std::collections::{BTreeMap, BTreeSet};

use crate::value::{Id, Value};
use crate::{Eval, invalid, limit};

pub(crate) const MAX_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_VALUES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct Buffer {
    ty: MirType,
    items: Vec<Value>,
    // Only keys with a generated hash callback need this parallel array.
    hashes: Vec<u64>,
}

#[derive(Debug)]
pub(crate) enum Data {
    Text(String),
    Counter(OpaqueId, i64),
    Buffer(Buffer),
    Class(ClassId, Vec<Value>),
    Boxed(WitnessTableId, Value),
}

impl Data {
    fn values(&self) -> &[Value] {
        match self {
            Self::Text(_) | Self::Counter(..) => &[],
            Self::Buffer(buffer) => &buffer.items,
            Self::Class(_, items) => items,
            Self::Boxed(_, value) => std::slice::from_ref(value),
        }
    }

    fn bytes(&self) -> usize {
        if let Self::Text(s) = self { s.len() } else { 0 }
    }

    fn references(&self, f: &mut impl FnMut(Id)) {
        for v in self.values() {
            v.visit_refs(f);
        }
    }
}

/// The claims on an object that the program holds until its end.
const UNCOUNTED: usize = usize::MAX;

struct Object {
    data: Data,
    strong: usize,
}

pub(crate) struct Heap<'m> {
    pub module: &'m MirModule,
    objects: BTreeMap<Id, Object>,
    values: usize,
    bytes: usize,
    pub allocations: u64,
    pub cursors: u64,
    pub peak: usize,
    pub retains: u64,
    dead: Vec<Id>,
    dropping: Option<Id>,
    literals: BTreeMap<String, Value>,
    constants: BTreeMap<FuncId, Value>,
}

impl<'m> Heap<'m> {
    pub fn new(module: &'m MirModule) -> Self {
        Self {
            module,
            objects: BTreeMap::new(),
            values: 0,
            bytes: 0,
            allocations: 0,
            cursors: 0,
            peak: 0,
            retains: 0,
            dead: Vec::new(),
            dropping: None,
            literals: BTreeMap::new(),
            constants: BTreeMap::new(),
        }
    }

    fn object(&self, id: Id) -> Eval<&Object> {
        self.objects
            .get(&id)
            .filter(|o| o.strong != 0)
            .ok_or_else(|| invalid(format!("use after release of allocation #{}", id.0)))
    }

    fn object_mut(&mut self, id: Id) -> Eval<&mut Object> {
        self.objects
            .get_mut(&id)
            .filter(|o| o.strong != 0)
            .ok_or_else(|| invalid(format!("use after release of allocation #{}", id.0)))
    }

    pub fn data(&self, id: Id) -> Eval<&Data> {
        Ok(&self.object(id)?.data)
    }

    /// Every object that a value refers to directly still has an owner.
    pub fn check_alive(&self, value: &Value) -> Eval<()> {
        let mut result = Ok(());
        value.visit_refs(&mut |id| {
            if result.is_ok() {
                result = self.object(id).map(|_| ());
            }
        });
        result
    }

    fn alloc(&mut self, data: Data) -> Eval<Value> {
        (self.values, self.bytes) =
            budget::allocation(self.values, self.bytes, data.values().len(), data.bytes())
                .ok_or_else(|| limit("live heap storage limit reached"))?;
        self.allocations += 1;
        let id = Id(self.allocations);
        self.objects.insert(id, Object { data, strong: 1 });
        self.peak = self.peak.max(self.objects.len());
        Ok(Value::Ref(id))
    }

    pub fn counter(&mut self, ty: Option<&MirType>, initial: i64) -> Eval<Value> {
        let Some(MirType::OpaqueHandle(handle)) = ty else {
            return Err(invalid("missing atomic handle type"));
        };
        self.alloc(Data::Counter(*handle, initial))
    }

    pub fn counter_mut(&mut self, value: &Value) -> Eval<&mut i64> {
        match &mut self.object_mut(value.id()?)?.data {
            Data::Counter(_, n) => Ok(n),
            _ => Err(invalid("expected an atomic counter")),
        }
    }

    pub fn text(&mut self, text: String) -> Eval<Value> {
        if text.is_empty() {
            return Ok(Value::Empty(MirType::String));
        }
        self.alloc(Data::Text(text))
    }

    /// Nobody counts this value and what it holds any more.
    fn keep(&mut self, value: &Value) -> Eval<()> {
        let mut work = Vec::new();
        value.visit_refs(&mut |id| work.push(id));
        while let Some(id) = work.pop() {
            let obj = self.object_mut(id)?;
            if obj.strong != UNCOUNTED {
                obj.strong = UNCOUNTED;
                obj.data.references(&mut |child| work.push(child));
            }
        }
        Ok(())
    }

    /// A list or dictionary that `maker` made is there until the program ends.
    pub fn keep_constant(&mut self, maker: FuncId, value: Value) -> Eval<()> {
        self.keep(&value)?;
        self.constants.insert(maker, value);
        Ok(())
    }

    pub fn constant_made_by(&self, maker: FuncId) -> Option<&Value> {
        self.constants.get(&maker)
    }

    /// A text that the program holds until its end.
    pub fn literal(&mut self, text: &str) -> Eval<Value> {
        if let Some(value) = self.literals.get(text) {
            return Ok(value.clone());
        }
        let value = self.text(text.to_owned())?;
        self.keep(&value)?;
        self.literals.insert(text.to_owned(), value.clone());
        Ok(value)
    }

    pub fn string(&self, value: &Value) -> Eval<&str> {
        if matches!(value, Value::Empty(MirType::String)) {
            return Ok("");
        }
        self.text_at(value.id()?)
    }

    pub fn text_at(&self, id: Id) -> Eval<&str> {
        match self.data(id)? {
            Data::Text(s) => Ok(s),
            _ => Err(invalid("expected a string buffer")),
        }
    }

    pub fn class(&mut self, id: ClassId, mut fields: Vec<Value>) -> Eval<Value> {
        let def = self
            .module
            .class_def(id)
            .ok_or_else(|| invalid(format!("unknown class {id}")))?;
        match def.kind {
            ClassKind::ArrayCursor { .. }
            | ClassKind::RangeCursor { .. }
            | ClassKind::StringCursor => self.cursors += 1,
            ClassKind::User | ClassKind::ClosureEnv => {}
            _ => {
                return Err(crate::unsupported(format!(
                    "class {} requires the task runtime",
                    def.name
                )));
            }
        }
        if fields.len() != def.fields.len() {
            return Err(invalid(format!("wrong field count for {}", def.name)));
        }
        for (field, value) in def.fields.iter().zip(&mut fields) {
            self.expect(&field.ty, value)?;
            if field.is_weak {
                let weak = self.downgrade(value)?;
                self.release(value)?;
                *value = weak;
            }
        }
        self.alloc(Data::Class(id, fields))
    }

    pub fn field(&self, id: Id, index: usize) -> Eval<&Value> {
        match self.data(id)? {
            Data::Class(_, fields) => fields
                .get(index)
                .ok_or_else(|| invalid(format!("no class field {index}"))),
            _ => Err(invalid("class field on a non-class value")),
        }
    }

    pub fn field_mut(&mut self, id: Id, index: usize) -> Eval<&mut Value> {
        match &mut self.object_mut(id)?.data {
            Data::Class(_, fields) => fields
                .get_mut(index)
                .ok_or_else(|| invalid(format!("no class field {index}"))),
            _ => Err(invalid("class field on a non-class value")),
        }
    }

    pub fn boxed(&mut self, witness: WitnessTableId, value: Value) -> Eval<Value> {
        let table = self
            .module
            .witness_table(witness)
            .ok_or_else(|| invalid("unknown witness table"))?;
        self.expect(&table.concrete_ty, &value)?;
        self.alloc(Data::Boxed(witness, value))
    }

    pub fn downgrade(&self, value: &Value) -> Eval<Value> {
        let Value::Enum(id, tag, fields) = value else {
            return Err(invalid("expected optional reference"));
        };
        if self.module.optional_payload(*id).is_none() {
            return Err(invalid("expected optional reference"));
        }
        match (*tag, fields.as_slice()) {
            (OPT_NONE_TAG, []) => Ok(Value::Weak(None)),
            (OPT_SOME_TAG, [Value::Ref(id)]) if matches!(self.data(*id)?, Data::Class(..)) => {
                Ok(Value::Weak(Some(*id)))
            }
            _ => Err(invalid("invalid weak reference payload")),
        }
    }

    pub fn upgrade(&mut self, weak: &Value) -> Eval<Option<Value>> {
        let Value::Weak(id) = weak else {
            return Err(invalid("weak load from strong storage"));
        };
        let Some(id) = id.filter(|id| {
            self.dropping != Some(*id) && self.objects.get(id).is_some_and(|obj| obj.strong != 0)
        }) else {
            return Ok(None);
        };
        let value = Value::Ref(id);
        self.retain(&value)?;
        Ok(Some(value))
    }

    pub fn retain(&mut self, value: &Value) -> Eval<()> {
        let mut result = Ok(());
        value.visit_refs(&mut |id| {
            if result.is_ok() {
                self.retains += 1;
                result = self.object_mut(id).map(|obj| {
                    if obj.strong != UNCOUNTED {
                        obj.strong += 1;
                    }
                });
            }
        });
        result
    }

    pub fn release(&mut self, value: &Value) -> Eval<()> {
        let mut result = Ok(());
        value.visit_refs(&mut |id| {
            if result.is_ok() {
                result = self.decrement(id);
            }
        });
        result
    }

    fn remove(&mut self, id: Id) -> Eval<Data> {
        let obj = self
            .objects
            .remove(&id)
            .ok_or_else(|| invalid(format!("double release of allocation #{}", id.0)))?;
        self.values -= 1 + obj.data.values().len();
        self.bytes -= obj.data.bytes();
        Ok(obj.data)
    }

    fn decrement(&mut self, id: Id) -> Eval<()> {
        let obj = self.object_mut(id)?;
        if obj.strong == UNCOUNTED {
            return Ok(());
        }
        obj.strong -= 1;
        if obj.strong == 0 && self.dropping != Some(id) {
            self.dead.push(id);
        }
        Ok(())
    }

    fn destroy(&mut self, id: Id) -> Eval<()> {
        let data = self.remove(id)?;
        for child in data.values() {
            self.release(child)?;
        }
        Ok(())
    }

    /// Like the native destruction worklist, decrement all children of a
    /// dead allocation before processing the newly dead objects in LIFO
    /// order. Pause for at most one Finch hook. Its releases join the same
    /// list, so a million siblings need only one additional call frame.
    pub fn next_drop(&mut self) -> Eval<Option<(FuncId, Id)>> {
        if self.dropping.is_some() {
            return Ok(None);
        }
        while let Some(id) = self.dead.pop() {
            let obj = self
                .objects
                .get_mut(&id)
                .ok_or_else(|| invalid("missing dead allocation"))?;
            if let Data::Class(class, _) = &obj.data
                && let Some(hook) = self.module.class_def(*class).and_then(|def| def.drop_fn)
            {
                // A temporary claim lets the hook read its own fields.
                // Weak references are already invalid and stay that way.
                self.dropping = Some(id);
                obj.strong = 1;
                return Ok(Some((hook, id)));
            }
            self.destroy(id)?;
        }
        Ok(None)
    }

    pub fn finished_drop(&mut self, id: Id) -> Eval<()> {
        if self.dropping != Some(id) || self.objects.get(&id).is_none_or(|obj| obj.strong != 0) {
            return Err(invalid(format!("Drop hook retained allocation #{}", id.0)));
        }
        self.dropping = None;
        self.destroy(id)
    }

    /// Independent cycle oracle. Subtract heap-internal edges to find roots,
    /// then mark their descendants. A leaked external retain stays visible.
    /// User code never runs while the unreachable group is being removed.
    pub fn collect(&mut self) -> Eval<()> {
        if self.objects.is_empty() || self.dropping.is_some() {
            return Ok(());
        }
        let mut roots: BTreeMap<_, _> =
            self.objects.iter().map(|(&id, o)| (id, o.strong)).collect();
        for obj in self.objects.values() {
            let mut broken = None;
            obj.data.references(&mut |id| match roots.get_mut(&id) {
                Some(count) if *count > 0 => *count -= 1,
                _ => broken = Some(id),
            });
            if let Some(id) = broken {
                return Err(invalid(format!(
                    "missing strong claim on allocation #{}",
                    id.0
                )));
            }
        }
        let mut work = Vec::new();
        for (id, count) in roots {
            // An unreachable cycle can own an acyclic resource. Leave that
            // resource and its fields intact for normal final release. Its
            // last incoming edge will be removed after every weak link to
            // the cycle is invalid. A Drop object in a cycle is still invalid.
            let resource = matches!(self.data(id)?, Data::Class(class, _)
                if self.module.class_def(*class).is_some_and(|def|
                    def.has_drop && !def.can_cycle && !def.reaches_cycle));
            if count > 0 || resource {
                work.push(id);
            }
        }
        let mut live = BTreeSet::new();
        while let Some(id) = work.pop() {
            if live.insert(id) {
                self.data(id)?.references(&mut |child| work.push(child));
            }
        }
        let dead: Vec<_> = self
            .objects
            .keys()
            .filter(|id| !live.contains(id))
            .copied()
            .collect();
        let mut outgoing = Vec::new();
        for id in dead {
            let data = self.remove(id)?;
            if let Data::Class(class, _) = &data
                && self
                    .module
                    .class_def(*class)
                    .is_some_and(|def| def.has_drop)
            {
                return Err(invalid("unreachable cycle contains a Drop hook"));
            }
            data.references(&mut |child| {
                if live.contains(&child) {
                    outgoing.push(child);
                }
            });
        }
        for id in outgoing {
            self.decrement(id)?;
        }
        Ok(())
    }

    pub fn check_empty(&mut self) -> Eval<()> {
        let kept = |obj: &&Id| self.objects[obj].strong == UNCOUNTED;
        for id in self
            .objects
            .keys()
            .filter(kept)
            .copied()
            .collect::<Vec<_>>()
        {
            self.remove(id)?;
        }
        if self.next_drop()?.is_some() {
            return Err(invalid("pending Drop hook after program exit"));
        }
        self.collect()?;
        if let Some((id, obj)) = self.objects.first_key_value() {
            return Err(invalid(format!(
                "leaked {} allocation(s), including #{} with {} strong claim(s)",
                self.objects.len(),
                id.0,
                obj.strong
            )));
        }
        Ok(())
    }

    /// Check the value, not just the declared type of the operand. This is
    /// deliberately separate from the static MIR verifier.
    pub fn expect(&self, expected: &MirType, v: &Value) -> Eval<()> {
        use MirType as T;
        use Value as V;
        if v.is_incomplete() {
            return Err(invalid("use of a value after a part of it was taken"));
        }
        let ok = match (expected, v) {
            (T::Void, V::Void)
            | (T::Bool, V::Bool(_))
            | (T::Float64, V::Float(_))
            | (T::RawPtr, V::Null | V::Bytes(_) | V::Scope(_) | V::Function(_)) => true,
            (T::OpaqueHandle(handle), V::Scope(_)) => self.module.scope_handle == Some(*handle),
            (T::Int { bits, signed }, V::Int(i)) => *bits == i.bits && *signed == i.signed,
            (T::Tuple(types), V::Tuple(fields)) => {
                self.expect_fields(types, fields)?;
                true
            }
            (T::Struct(ty), V::Struct(id, _)) => ty == id,
            (T::Enum(ty), V::Enum(id, _, _)) => ty == id,
            (ty, V::Empty(t)) => ty == t,
            (ty, V::Ref(id)) => match (ty, self.data(*id)?) {
                (T::String, Data::Text(_)) => true,
                (T::OpaqueHandle(handle), Data::Counter(id, _)) => handle == id,
                (_, Data::Buffer(buffer)) => *ty == buffer.ty,
                (T::Class(t), Data::Class(class, _)) => *t == *class,
                (T::Existential { traits, is_send }, Data::Boxed(witness, _)) => {
                    self.module.witness_table(*witness).is_some_and(|table| {
                        table.traits.starts_with(traits)
                            && (!is_send || table.concrete_ty.is_send(self.module))
                    })
                }
                _ => false,
            },
            (
                T::Closure {
                    abi, params, ret, ..
                },
                V::Closure(id, env),
            ) => {
                if let Some(env) = env {
                    self.object(*env)?;
                }
                self.module
                    .function(*id)
                    .is_some_and(|f| abi.matches_entry(f))
                    && self.signature(*id, 1, params, ret)
            }
            (T::FnPtr { params, ret }, V::Function(id)) => self.signature(*id, 0, params, ret),
            _ => false,
        };
        if !ok {
            return Err(invalid(format!(
                "expected {}, got {v:?}",
                format_type(self.module, expected)
            )));
        }
        Ok(())
    }

    fn signature(&self, id: FuncId, hidden: usize, params: &[MirType], ret: &MirType) -> bool {
        self.module.function(id).is_some_and(|func| {
            func.return_ty == *ret
                && func.params.len() == params.len() + hidden
                && func
                    .params
                    .iter()
                    .skip(hidden)
                    .zip(params)
                    .all(|(&p, t)| func.local_decl(p).is_some_and(|d| d.ty == *t))
        })
    }

    pub fn expect_fields(&self, types: &[MirType], values: &[Value]) -> Eval<()> {
        if types.len() != values.len() {
            return Err(invalid("wrong aggregate field count"));
        }
        for (ty, value) in types.iter().zip(values) {
            self.expect(ty, value)?;
        }
        Ok(())
    }

    pub fn variant(&self, ty: &MirType, tag: u32, fields: Vec<Value>) -> Eval<Value> {
        let MirType::Enum(id) = ty else {
            return Err(invalid("expected enum destination"));
        };
        let variant = self
            .module
            .enum_def(*id)
            .and_then(|def| def.variant_by_tag(tag))
            .ok_or_else(|| invalid(format!("invalid variant #{tag} of {id}")))?;
        self.expect_fields(&variant.fields, &fields)?;
        Ok(Value::Enum(*id, tag, fields))
    }

    /// `.some(value)` or `nil` of the optional type `ty`.
    pub fn optional(&self, ty: &MirType, value: Option<Value>) -> Eval<Value> {
        let tag = if value.is_some() {
            OPT_SOME_TAG
        } else {
            OPT_NONE_TAG
        };
        self.variant(ty, tag, value.into_iter().collect())
    }
}
