//! Symbol-by-symbol models of the operations understood by this engine.
//! Unknown calls are never dispatched to the host, including on failure.
mod endian;

use finch_abi::prelude_cases::{NormalizationFormCase, PreludeCase};
use finch_abi::{builtins::BuiltinId, symbols::*, test_case::Verdict};
use finch_mir::{FuncId, MirType};
use finch_text::Field;
use std::collections::BTreeMap;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use crate::heap::{Heap, MAX_BYTES, MAX_VALUES};
use crate::value::Value;
use crate::{Eval, Options, invalid, limit, trap, unsupported};

#[derive(Default)]
struct ScopeState {
    cancelled: bool,
    drained: bool,
}

pub(crate) struct Runtime<'a> {
    pub stdout: String,
    pub stderr: String,
    argv: &'a [String],
    scopes: BTreeMap<u64, ScopeState>,
    counters: BTreeMap<i64, Value>,
    next_scope: u64,
}

impl<'a> Runtime<'a> {
    pub fn new(options: &'a Options) -> Self {
        Self {
            stdout: String::new(),
            stderr: String::new(),
            counters: BTreeMap::new(),
            argv: &options.argv,
            scopes: BTreeMap::new(),
            next_scope: 0,
        }
    }

    pub fn finish(&mut self, heap: &mut Heap<'_>) -> Eval<()> {
        // Native module slots keep one claim for the process lifetime.
        for (_, value) in std::mem::take(&mut self.counters) {
            heap.release(&value)?;
        }
        if self.scopes.is_empty() {
            Ok(())
        } else {
            Err(invalid("traversal scope was not ended"))
        }
    }

    fn line(&mut self, value: &str, stderr: bool) -> Eval<Value> {
        let target = if stderr {
            &mut self.stderr
        } else {
            &mut self.stdout
        };
        if value.len() >= MAX_BYTES - target.len() {
            return Err(limit("output limit reached"));
        }
        target.push_str(value);
        target.push('\n');
        Ok(Value::Void)
    }

    fn scope(&mut self, id: u64) -> Eval<&mut ScopeState> {
        self.scopes
            .get_mut(&id)
            .ok_or_else(|| invalid("invalid or ended traversal scope"))
    }

    pub fn builtin(
        &mut self,
        heap: &mut Heap<'_>,
        id: BuiltinId,
        args: &[Value],
        dest: Option<&MirType>,
    ) -> Eval<Value> {
        match (id, args) {
            (BuiltinId::rt_term_write, [s, Value::Bool(stderr)]) => {
                self.line(heap.string(s)?, *stderr)?;
                Ok(Value::Bool(true))
            }
            (
                BuiltinId::rt_format_int | BuiltinId::rt_format_float | BuiltinId::rt_format_text,
                [value, flags, fill, width, precision],
            ) => {
                // Read only interpreted values. The native ABI wrappers take
                // buffer pointers and must never run inside the interpreter.
                let field = Field::new(
                    flags.signed_word()?,
                    heap.string(fill)?,
                    width.signed_word()?,
                    precision.signed_word()?,
                )
                .ok_or_else(|| trap("invalid format dimensions"))?
                .with_byte_limit(MAX_BYTES);
                let rendered = match (id, value) {
                    (BuiltinId::rt_format_int, n) => field.integer(n.signed_word()?),
                    (BuiltinId::rt_format_float, Value::Float(n)) => field.float(*n),
                    (BuiltinId::rt_format_text, text) => field.text(heap.string(text)?),
                    _ => return Err(invalid("invalid format operand")),
                };
                heap.text(rendered.ok_or_else(|| limit("formatted field is too large"))?)
            }
            (BuiltinId::rt_process_args, []) => {
                let bytes = argument_wire(self.argv)?;
                heap.array(MirType::u8(), bytes.into_iter().map(Value::byte).collect())
            }
            (BuiltinId::rt_endian_read_u16, _) => endian::read::<2>(heap, args, dest),
            (BuiltinId::rt_endian_read_u32, _) => endian::read::<4>(heap, args, dest),
            (BuiltinId::rt_endian_read_u64, _) => endian::read::<8>(heap, args, dest),
            (BuiltinId::rt_endian_append_u16, _) => endian::append::<2>(heap, args),
            (BuiltinId::rt_endian_append_u32, _) => endian::append::<4>(heap, args),
            (BuiltinId::rt_endian_append_u64, _) => endian::append::<8>(heap, args),
            (BuiltinId::rt_endian_write_u16, _) => endian::write::<2>(heap, args, dest),
            (BuiltinId::rt_endian_write_u32, _) => endian::write::<4>(heap, args, dest),
            (BuiltinId::rt_endian_write_u64, _) => endian::write::<8>(heap, args, dest),
            (BuiltinId::rt_endian_widen_f32, [word]) => {
                Ok(Value::Float(endian::widen(word.unsigned_word()? as u32)))
            }
            (BuiltinId::rt_endian_narrow_f32, [Value::Float(f)]) => {
                Ok(Value::word(endian::narrow(*f).into()))
            }
            (BuiltinId::rt_text_parse_float64, [text]) => {
                let value = heap
                    .string(text)?
                    .parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite());
                optional(heap, dest, value.map(Value::Float))
            }
            (BuiltinId::rt_text_valid_scalar, [value]) => {
                let code = u32::try_from(value.signed_word()?).ok();
                Ok(Value::Bool(code.and_then(char::from_u32).is_some()))
            }
            (
                BuiltinId::rt_test_comparison,
                [label, relation, actual, expected, Value::Bool(are_texts)],
            ) => {
                let lines = finch_text::comparison(
                    heap.string(label)?,
                    heap.string(relation)?,
                    heap.string(actual)?,
                    heap.string(expected)?,
                    *are_texts,
                );
                heap.text(lines)
            }
            (BuiltinId::rt_text_from_scalars, [scalars]) => {
                heap.expect(&MirType::array(MirType::u32()), scalars)?;
                let mut text = String::new();
                for scalar in heap.items(scalars)? {
                    if let Some(ch) = char::from_u32(scalar.integer()? as u32) {
                        text.push(ch);
                    }
                }
                heap.text(text)
            }
            _ => Err(unsupported(format!("builtin {}", id.declaration().symbol))),
        }
    }

    pub fn call(
        &mut self,
        heap: &mut Heap<'_>,
        name: &str,
        args: Vec<Value>,
        dest: Option<&MirType>,
    ) -> Eval<Value> {
        use Value::*;
        match (name, args.as_slice()) {
            // Zero selects the direct harness, which runs all selected cases.
            (RT_TEST_CASE_INDEX, [Int(_)]) => Ok(Value::int(0)),
            // One task and no log. A failed check stops the whole program.
            (RT_TEST_CASE_PROGRESS, [Int(_)]) => Ok(Bool(true)),
            (RT_TEST_CASE_BEGIN, [Int(_), Int(tries)]) if tries.value == 0 => Ok(Void),
            // No limit holds here, of time or of memory.
            (RT_TEST_MEMORY_LIMIT, [Int(_), Bool(_)]) => Ok(Void),
            (RT_TEST_CASE_BEGIN, _) => Err(unsupported("a test that takes a `testing.Draw`")),
            (RT_TEST_CASE_END, [Bool(true)]) => Ok(Value::int(Verdict::Passed as i64)),
            (RT_TEST_NOTE | RT_TEST_REQUIRE, [text]) => {
                Err(trap(format!("assertion failed: {}", heap.string(text)?)))
            }
            (RT_PRINT_BOOL, [Bool(v)]) => self.line(&v.to_string(), false),
            (RT_PRINT_I64 | RT_PRINT_U64, [Int(v)]) => self.line(&v.value.to_string(), false),
            (RT_PRINT_F64, [Float(f)]) => self.line(&f.to_string(), false),
            (RT_PRINT_STR, [s]) => self.line(heap.string(s)?, false),
            (RT_ASSERT_FAIL | RT_PRECONDITION_FAIL, [Bytes(id), n]) => {
                let message = if let Some(id) = id {
                    heap.text_at(*id)?
                        .get(..n.index()?)
                        .ok_or_else(|| invalid("invalid diagnostic string length"))?
                } else {
                    ""
                };
                let what = if name == RT_ASSERT_FAIL {
                    "assertion failed"
                } else {
                    "precondition failed"
                };
                Err(trap(if message.is_empty() || message == what {
                    what.into()
                } else {
                    format!("{what}: {message}")
                }))
            }

            // A single task can use Atomic<Int> to observe callback order.
            // Each module slot keeps one owner. Each read gets another.
            (RT_MODULE_ATOMIC, [slot, initial]) => {
                let entry = self.counters.entry(slot.signed_word()?);
                let counter = match entry {
                    std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::btree_map::Entry::Vacant(e) => {
                        e.insert(heap.counter(dest, initial.signed_word()?)?)
                    }
                };
                heap.retain(counter)?;
                Ok(counter.clone())
            }
            (RT_CONSTANT_KEEP, [maker, made]) => {
                let maker = FuncId::new(maker.signed_word()? as u32);
                heap.keep_constant(maker, made.clone())?;
                Ok(Void)
            }
            (RT_ATOMIC_NEW, [initial]) => heap.counter(dest, initial.signed_word()?),
            (RT_ATOMIC_READ, [counter]) => Ok(Value::int(*heap.counter_mut(counter)?)),
            (RT_ATOMIC_STORE, [counter, value]) => {
                *heap.counter_mut(counter)? = value.signed_word()?;
                Ok(Void)
            }
            (RT_ATOMIC_FETCH_ADD | RT_ATOMIC_ADD, [counter, delta]) => {
                let slot = heap.counter_mut(counter)?;
                let before = *slot;
                *slot = before
                    .checked_add(delta.signed_word()?)
                    .ok_or_else(|| trap("atomic addition overflow"))?;
                Ok(Value::int(if name == RT_ATOMIC_ADD {
                    *slot
                } else {
                    before
                }))
            }

            // Room for more entries has no observable effect.
            (RT_ARRAY_NEW | RT_SET_NEW | RT_DICT_NEW, [_]) => match dest {
                Some(ty) => Ok(Value::Empty(ty.clone())),
                None => Err(invalid("missing collection type")),
            },
            (RT_ARRAY_LEN, [a]) => Ok(Value::int(heap.items(a)?.len() as i64)),
            (RT_ARRAY_PUSH, [a, value]) => heap.update(a.clone(), None, value.clone()),
            (RT_ARRAY_APPEND_ALL, [a, more]) => {
                let added = heap.items(more)?.to_vec();
                let mut items = added.into_iter();
                items.try_fold(a.clone(), |array, item| heap.update(array, None, item))
            }
            (RT_ARRAY_INSERT, [a, value, i]) => {
                heap.insert(a.clone(), i.signed_word()?, value.clone())
            }
            (RT_ARRAY_REMOVE, [a, i]) => heap.take_out(a.clone(), i.signed_word()?),
            (RT_ARRAY_SET, [a, i, value]) => {
                heap.update(a.clone(), Some(i.index()?), value.clone())
            }
            (RT_ARRAY_GET, [a, i]) => {
                let value = heap.element(a, i.index()?)?.clone();
                heap.retain(&value)?;
                Ok(value)
            }
            (RT_ARRAY_SAME_BYTES, [a, b]) => {
                let numbers = |array| heap.items(array)?.iter().map(Value::integer).collect();
                let (a, b): (Result<Vec<_>, _>, Result<Vec<_>, _>) = (numbers(a), numbers(b));
                Ok(Bool(a? == b?))
            }
            (RT_ARRAY_SLICE, [array, lo, hi]) => {
                let Some(MirType::Array(ty)) = dest else {
                    return Err(invalid("missing array slice result type"));
                };
                let items = heap
                    .items(array)?
                    .get(lo.index()?..hi.index()?)
                    .ok_or_else(|| trap("array slice out of bounds"))?
                    .to_vec();
                for v in &items {
                    heap.retain(v)?;
                }
                heap.array((**ty).clone(), items)
            }
            (RT_ARRAY_JOIN_STRINGS, [a, separator]) => {
                let sep = heap.string(separator)?;
                let mut result = String::new();
                for (index, item) in heap.items(a)?.iter().enumerate() {
                    let s = heap.string(item)?;
                    if result.len() + sep.len() + s.len() > MAX_BYTES {
                        return Err(limit("joined text is too long"));
                    }
                    if index > 0 {
                        result.push_str(sep);
                    }
                    result.push_str(s);
                }
                heap.text(result)
            }

            (RT_DICT_LEN | RT_SET_LEN, [t]) => heap.table_len(t, name == RT_DICT_LEN),
            (RT_DICT_KEYS_ARRAY, [t]) => heap.snapshot(t, true, false),
            (RT_DICT_VALUES_ARRAY, [t]) => heap.snapshot(t, true, true),
            (
                RT_SET_UNION
                | RT_SET_INTERSECTION
                | RT_SET_SUBTRACTING
                | RT_SET_SYMMETRIC_DIFFERENCE
                | RT_SET_IS_DISJOINT
                | RT_SET_IS_SUBSET,
                [a, b],
            ) => {
                let result = heap.set_operation(name, a, b)?;
                release_consumed(heap, name, a)?;
                Ok(result)
            }
            (RT_SET_TO_ARRAY, [t]) => heap.snapshot(t, false, false),

            (RT_STRING_CONTAINS, [s, n]) => Ok(Bool(heap.string(s)?.contains(heap.string(n)?))),
            (RT_STRING_NORMALIZE, [s, form]) => {
                let text = heap.string(s)?;
                let form = u32::try_from(form.integer()?).ok();
                heap.text(match form.and_then(NormalizationFormCase::from_tag) {
                    Some(NormalizationFormCase::Nfc) => text.nfc().collect(),
                    Some(NormalizationFormCase::Nfd) => text.nfd().collect(),
                    Some(NormalizationFormCase::Nfkc) => text.nfkc().collect(),
                    Some(NormalizationFormCase::Nfkd) => text.nfkd().collect(),
                    None => return Err(invalid("unknown Unicode normalization form")),
                })
            }
            (RT_STRING_UTF8_TO_ARRAY, [s]) => {
                let text = heap.string(s)?;
                if text.len() > MAX_VALUES {
                    return Err(limit("byte array is too large"));
                }
                heap.array(MirType::u8(), text.bytes().map(Value::byte).collect())
            }
            (RT_STRING_SCALARS_TO_ARRAY, [s]) => {
                let text = heap.string(s)?;
                if text.chars().count() > MAX_VALUES {
                    return Err(limit("scalar array is too large"));
                }
                let items = text
                    .chars()
                    .map(|c| {
                        Int(crate::number::Integer {
                            value: u32::from(c).into(),
                            bits: 32,
                            signed: false,
                        })
                    })
                    .collect();
                heap.array(MirType::u32(), items)
            }
            (RT_STRING_BYTE_LEN, [s]) => Ok(Value::int(heap.string(s)?.len() as i64)),
            (RT_STRING_BYTE_AT, [s, i]) => heap
                .string(s)?
                .as_bytes()
                .get(i.index()?)
                .copied()
                .map(Value::byte)
                .ok_or_else(|| trap("string byte index out of bounds")),
            (RT_STRING_BYTES_PTR, [s]) => {
                heap.string(s)?;
                Ok(Bytes(s.identity()?))
            }
            (RT_STRING_CLUSTER_COUNT, [s]) => {
                Ok(Value::int(heap.string(s)?.graphemes(true).count() as i64))
            }
            (RT_STRING_SCALAR_COUNT, [s]) => Ok(Value::int(heap.string(s)?.chars().count() as i64)),
            (RT_STRING_CLUSTER_AT, [s, i]) => {
                let suffix = heap
                    .string(s)?
                    .get(i.index()?..)
                    .ok_or_else(|| trap("invalid string cursor offset"))?;
                let cluster = suffix
                    .graphemes(true)
                    .next()
                    .ok_or_else(|| trap("string cursor past end"))?;
                heap.text(cluster.into())
            }
            (RT_STRING_EQ, [a, b]) => Ok(Bool(heap.string(a)? == heap.string(b)?)),
            (RT_STRING_HASH, [s, Int(first), Int(second)])
                if first.ty() == MirType::u64() && second.ty() == MirType::u64() =>
            {
                use std::hash::Hasher;
                let mut hasher = siphasher::sip::SipHasher13::new_with_keys(
                    first.value as u64,
                    second.value as u64,
                );
                hasher.write(heap.string(s)?.as_bytes());
                Ok(Value::word(hasher.finish()))
            }
            // A seed of its own. What a program prints must not depend on it.
            (RT_HASH_WORD, [Int(word)]) if word.ty() == MirType::u64() => {
                let hasher = siphasher::sip::SipHasher13::new_with_keys(1, 2);
                Ok(Value::word(hasher.hash(&(word.value as u64).to_le_bytes())))
            }
            (RT_STRING_CMP, [a, b]) => {
                let ordering = heap.string(a)?.cmp(heap.string(b)?) as i32;
                Ok(Int(crate::number::Integer::literal(
                    ordering.into(),
                    32,
                    true,
                )?))
            }
            (RT_STRING_CONCAT, [a, b]) => {
                let text = heap.string(a)?.to_owned() + heap.string(b)?;
                let joined = heap.text(text)?;
                release_consumed(heap, name, a)?;
                Ok(joined)
            }
            (RT_STRING_FROM_I64, [Int(i)]) => heap.text(i.value.to_string()),
            (RT_STRING_FROM_BOOL, [Bool(b)]) => heap.text(b.to_string()),
            (RT_STRING_PREFIX | RT_STRING_SUFFIX, [s, n]) => {
                let count = n.integer()?.max(0) as usize;
                let text = heap.string(s)?;
                let result = if name == RT_STRING_PREFIX {
                    text.graphemes(true).take(count).collect()
                } else {
                    let start = text
                        .grapheme_indices(true)
                        .rev()
                        .take(count)
                        .last()
                        .map_or(text.len(), |(i, _)| i);
                    text[start..].to_owned()
                };
                heap.text(result)
            }
            (RT_STRING_REPEATING, [s, n]) => {
                let text = heap.string(s)?;
                let n = n.integer()?.max(0) as usize;
                if text.len().saturating_mul(n) > MAX_BYTES {
                    return Err(limit("repeated text is too long"));
                }
                heap.text(text.repeat(n))
            }
            (RT_STRING_SLICE_UTF8, [s, lo, hi]) => {
                let bounds = usize::try_from(lo.integer()?)
                    .ok()
                    .zip(usize::try_from(hi.integer()?).ok());
                let text = heap.string(s)?;
                let result = bounds
                    .and_then(|(start, end)| text.get(start..end))
                    .map(str::to_owned);
                optional_text(heap, dest, result)
            }
            (RT_STRING_FROM_UTF8_ARRAY | RT_STRING_FROM_UTF8_LOSSY_ARRAY, [bytes]) => {
                let bytes: Vec<u8> = heap
                    .items(bytes)?
                    .iter()
                    .map(|b| u8::try_from(b.integer()?).map_err(|_| invalid("expected a byte")))
                    .collect::<Eval<_>>()?;
                if name == RT_STRING_FROM_UTF8_ARRAY {
                    optional_text(heap, dest, String::from_utf8(bytes).ok())
                } else {
                    heap.text(String::from_utf8_lossy(&bytes).into_owned())
                }
            }
            // Plain for loops open a traversal scope even if no task is
            // spawned. Track that lifecycle without pretending to schedule
            // children. The first actual spawn is an unsupported operation.
            (RT_SCOPE_BEGIN, [Null]) => {
                self.next_scope += 1;
                self.scopes.insert(self.next_scope, ScopeState::default());
                Ok(Scope(self.next_scope))
            }
            (RT_SCOPE_CANCEL, [Scope(id)]) => {
                self.scope(*id)?.cancelled = true;
                Ok(Void)
            }
            (RT_SCOPE_DRAIN, [Scope(id)]) => {
                self.scope(*id)?.drained = true;
                Ok(Void)
            }
            (RT_SCOPE_END, [Scope(id)]) => {
                if !self.scope(*id)?.drained {
                    return Err(invalid("ending an undrained traversal scope"));
                }
                self.scopes.remove(id);
                Ok(Void)
            }
            (RT_CANCEL_IS_REQUESTED, [Scope(id)]) => Ok(Bool(self.scope(*id)?.cancelled)),
            (RT_CANCEL_IS_REQUESTED, [Null]) => Ok(Bool(false)),
            // A yield has no other runnable task to switch to.
            (RT_YIELD_NOW | RT_POLL_CHECK, [Null]) => Ok(Void),
            _ => Err(unsupported(format!(
                "runtime call {name} with {} argument(s)",
                args.len()
            ))),
        }
    }
}

fn optional_text(heap: &mut Heap<'_>, ty: Option<&MirType>, text: Option<String>) -> Eval<Value> {
    let value = text.map(|s| heap.text(s)).transpose()?;
    optional(heap, ty, value)
}

fn optional(heap: &Heap<'_>, dest: Option<&MirType>, value: Option<Value>) -> Eval<Value> {
    let Some(ty) = dest else {
        // A discarded result has no enum ID. Return its payload so resume
        // releases any owned allocation just as it would for the enum.
        return Ok(value.unwrap_or(Value::Void));
    };
    heap.optional(ty, value)
}

/// Native code gives its claim on the first operand to an operation that may
/// edit it in place. The models here always build a new value.
fn release_consumed(heap: &mut Heap<'_>, name: &str, first: &Value) -> Eval<()> {
    if consumes_first_argument(name) {
        heap.release(first)?;
    }
    Ok(())
}

/// process.args() decodes a status byte followed by a big-endian count
/// and length-prefixed UTF-8 strings. Use only explicitly supplied argv.
fn argument_wire(argv: &[String]) -> Eval<Vec<u8>> {
    let mut wire = vec![1];
    wire.extend_from_slice(&(argv.len() as u32).to_be_bytes());
    for arg in argv {
        if arg.len() + wire.len() + 4 > MAX_VALUES {
            return Err(limit("argument list is too large"));
        }
        wire.extend_from_slice(&(arg.len() as u32).to_be_bytes());
        wire.extend_from_slice(arg.as_bytes());
    }
    Ok(wire)
}
