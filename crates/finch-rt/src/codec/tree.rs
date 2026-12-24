//! A parsed document in four flat lists. A value has a fixed size and no
//! allocation of its own, so a text that is wrong for its type cannot use much
//! more memory than a right one. Keys and strings lie one after the other in
//! `text`, without quotes and with their escapes replaced.

use std::hash::BuildHasher;

use super::{HashMap, HashSeed};

/// A part of one of the lists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) start: usize,
    pub(crate) len: usize,
}

impl Span {
    pub(crate) fn of<T>(self, list: &[T]) -> &[T] {
        let rest = list.get(self.start..).unwrap_or_default();
        rest.get(..self.len).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum CodecNode {
    Null,
    Bool(bool),
    Int(i64),
    /// An integer that only fits an unsigned word.
    Unsigned(u64),
    Float(f64),
    Str(Span),
    /// The indices of the elements, in `items`.
    Array(Span),
    /// The entries in the order of the text, in `fields`.
    Object(Span),
}

/// One entry of an object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Field {
    pub(crate) key: Span,
    pub(crate) value: usize,
}

/// Every container follows its contents in `nodes`.
#[derive(Debug, Default)]
pub(crate) struct Tree {
    pub(crate) nodes: Vec<CodecNode>,
    pub(crate) items: Vec<usize>,
    pub(crate) fields: Vec<Field>,
    pub(crate) text: String,
    /// The type names of Tiny records, by ascending node.
    pub(crate) names: Vec<(usize, Span)>,
}

impl Tree {
    pub(crate) fn text(&self, span: Span) -> &str {
        let end = span.start.saturating_add(span.len);
        self.text.get(span.start..end).unwrap_or_default()
    }

    pub(crate) fn items(&self, node: usize) -> Option<&[usize]> {
        match self.nodes.get(node)? {
            CodecNode::Array(span) => Some(span.of(&self.items)),
            _ => None,
        }
    }

    pub(crate) fn object(&self, node: usize) -> Option<&[Field]> {
        match self.nodes.get(node)? {
            CodecNode::Object(span) => Some(span.of(&self.fields)),
            _ => None,
        }
    }

    /// The type name that a Tiny record states.
    pub(crate) fn name(&self, node: usize) -> Option<&str> {
        let at = self.names.binary_search_by_key(&node, |(at, _)| *at);
        let (_, span) = self.names.get(at.ok()?)?;
        Some(self.text(*span))
    }
}

/// The fields of one open record that its decoder has asked for.
#[derive(Default)]
pub(crate) struct Visited {
    first: u64,
    more: Vec<u64>,
    count: usize,
    /// Decoders mostly ask in the order of the text. Look here first.
    next: usize,
}

impl Visited {
    pub(crate) fn count(&self) -> usize {
        self.count
    }

    pub(crate) fn contains(&self, field: usize) -> bool {
        let word = match (field / 64).checked_sub(1) {
            None => Some(&self.first),
            Some(at) => self.more.get(at),
        };
        word.is_some_and(|word| word >> (field % 64) & 1 == 1)
    }

    fn insert(&mut self, field: usize) {
        if self.contains(field) {
            return;
        }
        let word = match (field / 64).checked_sub(1) {
            None => Some(&mut self.first),
            Some(at) => {
                if self.more.len() <= at {
                    self.more.resize(at + 1, 0);
                }
                self.more.get_mut(at)
            }
        };
        if let Some(word) = word {
            *word |= 1 << (field % 64);
            self.count += 1;
        }
    }
}

/// Record the selected field before handing out its value. A missing field
/// must leave the visit set unchanged.
pub(crate) fn visit_field(
    text: &str,
    fields: &[Field],
    visited: &mut Visited,
    key: &str,
) -> Option<usize> {
    let is_key = |field: &Field| {
        field.key.len == key.len() && field.key.of(text.as_bytes()) == key.as_bytes()
    };
    let (before, after) = fields.split_at(visited.next.min(fields.len()));
    let found = after.iter().position(is_key).map(|at| at + before.len());
    let at = found.or_else(|| before.iter().position(is_key))?;
    visited.insert(at);
    visited.next = at + 1;
    fields.get(at).map(|field| field.value)
}

/// Finds a repeated key while an object is read. A few keys are compared one
/// by one. A text can have any number, so more of them get a table.
#[derive(Default)]
pub(crate) struct Keys {
    table: Option<HashMap<u64, usize, HashSeed>>,
}

const FEW_KEYS: usize = 16;

impl Keys {
    /// Whether `key` is one of the keys of `fields`. The caller then adds it.
    pub(crate) fn repeats(&mut self, text: &str, fields: &[Field], key: Span) -> bool {
        let same = |field: &Field| field.key.of(text.as_bytes()) == key.of(text.as_bytes());
        if fields.len() < FEW_KEYS {
            return fields.iter().any(same);
        }
        let table = self.table.get_or_insert_with(|| {
            let mut table = HashMap::default();
            for (at, field) in fields.iter().enumerate() {
                let hash = hash(&table, text, field.key);
                table.entry(hash).or_insert(at);
            }
            table
        });
        let hash = hash(table, text, key);
        match table.get(&hash).and_then(|at| fields.get(*at)) {
            None => {
                table.insert(hash, fields.len());
                false
            }
            Some(field) if same(field) => true,
            // Two different keys with one hash. The table only has the first.
            Some(_) => fields.iter().any(same),
        }
    }
}

fn hash(table: &HashMap<u64, usize, HashSeed>, text: &str, key: Span) -> u64 {
    table.hasher().hash_one(key.of(text.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(keys: &[&str]) -> (String, Vec<Field>) {
        let mut text = String::new();
        let mut fields = Vec::new();
        for (value, key) in keys.iter().enumerate() {
            let key_span = Span {
                start: text.len(),
                len: key.len(),
            };
            text.push_str(key);
            fields.push(Field {
                key: key_span,
                value,
            });
        }
        (text, fields)
    }

    #[test]
    fn a_node_stays_small() {
        assert_eq!(size_of::<CodecNode>(), 24);
    }

    #[test]
    fn fields_are_found_in_any_order_and_counted_once() {
        let keys: Vec<_> = (0..200).map(|n| format!("k{n}")).collect();
        let keys: Vec<_> = keys.iter().map(String::as_str).collect();
        let (text, fields) = fields(&keys);
        let mut visited = Visited::default();
        for at in [0, 1, 2, 199, 5, 63, 64, 65, 128, 5, 0] {
            assert_eq!(
                visit_field(&text, &fields, &mut visited, keys[at]),
                Some(at)
            );
            assert!(visited.contains(at));
        }
        assert_eq!(visit_field(&text, &fields, &mut visited, "k"), None);
        assert_eq!(visit_field(&text, &fields, &mut visited, "k200"), None);
        assert_eq!(visited.count(), 9);
        assert!(!visited.contains(3) && !visited.contains(127) && !visited.contains(1000));
    }

    #[test]
    fn a_repeated_key_is_found_among_few_and_many() {
        let keys: Vec<_> = (0..100).map(|n| format!("k{n}")).collect();
        let mut names: Vec<_> = keys.iter().map(String::as_str).collect();
        for repeated in [0, 7, 15, 16, 60, 99] {
            names.push(&keys[repeated]);
            let (text, fields) = fields(&names);
            let mut seen = Keys::default();
            for (at, field) in fields.iter().enumerate() {
                let known = &fields[..at];
                assert_eq!(seen.repeats(&text, known, field.key), at == 100, "{at}");
            }
            // The table can also begin with all of them.
            assert!(Keys::default().repeats(&text, &fields[..100], fields[100].key));
            names.pop();
        }
    }
}
