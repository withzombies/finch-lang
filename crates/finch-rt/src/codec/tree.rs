//! A parsed document in four flat lists. A value has a fixed size and no
//! allocation of its own, so a text that is wrong for its type cannot use much
//! more memory than a right one. Keys and strings lie one after the other in
//! `text`, without quotes and with their escapes replaced.

use std::hash::BuildHasher;

use super::HashSeed;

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
}

const EMPTY_SLOT: usize = usize::MAX;
const FEW_KEYS: usize = 16;

/// Single-pass hash index over an object's `Field` slice.
///
/// Each key is hashed once with `S` (`SipHash-1-3` in production) and stored
/// in a power-of-two bucket chain (`buckets` + `next`) alongside its `u64`
/// digest (`hashes`). Lookups never run a second `SipHash` pass over a `u64`
/// digest, rehashing reuses stored digests without re-reading `text`, and
/// 64-bit hash collisions walk only that bucket's chain in `O(1)` expected time.
struct FieldIndex<S = HashSeed> {
    seed: S,
    buckets: Vec<usize>,
    next: Vec<usize>,
    hashes: Vec<u64>,
}

impl<S: BuildHasher> FieldIndex<S> {
    fn from_fields_with_seed(seed: S, text: &str, fields: &[Field]) -> Self {
        let cap = fields
            .len()
            .saturating_mul(2)
            .next_power_of_two()
            .max(FEW_KEYS * 2);
        let mask = cap - 1;
        let mut buckets = vec![EMPTY_SLOT; cap];
        let mut next = vec![EMPTY_SLOT; fields.len()];
        let mut hashes = Vec::with_capacity(fields.len());
        for field in fields {
            hashes.push(seed.hash_one(field.key.of(text.as_bytes())));
        }
        // Link from back to front so earlier indices appear first in each bucket chain.
        for at in (0..fields.len()).rev() {
            if let Some(&hash) = hashes.get(at) {
                let slot = (hash as usize) & mask;
                if let (Some(head), Some(link)) = (buckets.get_mut(slot), next.get_mut(at)) {
                    *link = *head;
                    *head = at;
                }
            }
        }
        Self {
            seed,
            buckets,
            next,
            hashes,
        }
    }

    #[inline]
    fn hash_bytes(&self, bytes: &[u8]) -> u64 {
        self.seed.hash_one(bytes)
    }

    fn find(&self, text: &str, fields: &[Field], key: &[u8], hash: u64) -> Option<usize> {
        let mask = self.buckets.len().checked_sub(1)?;
        let mut cur = *self.buckets.get((hash as usize) & mask)?;
        while cur != EMPTY_SLOT {
            let field = fields.get(cur)?;
            if self.hashes.get(cur) == Some(&hash)
                && field.key.len == key.len()
                && field.key.of(text.as_bytes()) == key
            {
                return Some(cur);
            }
            cur = *self.next.get(cur)?;
        }
        None
    }

    fn insert(&mut self, index: usize, hash: u64) {
        if self.next.len().saturating_mul(2) >= self.buckets.len() {
            self.grow();
        }
        if self.hashes.len() == index && self.next.len() == index {
            let mask = self.buckets.len().saturating_sub(1);
            let slot = (hash as usize) & mask;
            let head = self.buckets.get(slot).copied().unwrap_or(EMPTY_SLOT);
            self.hashes.push(hash);
            self.next.push(head);
            if let Some(bucket) = self.buckets.get_mut(slot) {
                *bucket = index;
            }
        }
    }

    fn grow(&mut self) {
        let new_cap = self
            .buckets
            .len()
            .saturating_mul(2)
            .next_power_of_two()
            .max(FEW_KEYS * 2);
        let mask = new_cap - 1;
        self.buckets.clear();
        self.buckets.resize(new_cap, EMPTY_SLOT);
        for item in &mut self.next {
            *item = EMPTY_SLOT;
        }
        for at in (0..self.hashes.len()).rev() {
            if let Some(&hash) = self.hashes.get(at) {
                let slot = (hash as usize) & mask;
                if let (Some(head), Some(link)) =
                    (self.buckets.get_mut(slot), self.next.get_mut(at))
                {
                    *link = *head;
                    *head = at;
                }
            }
        }
    }
}

impl FieldIndex<HashSeed> {
    fn from_fields(text: &str, fields: &[Field]) -> Self {
        Self::from_fields_with_seed(HashSeed::default(), text, fields)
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
    /// Lazily populated on the first non-sequential lookup of a large object.
    index: Option<FieldIndex>,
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
    let key_bytes = key.as_bytes();
    let is_key = |field: &Field| {
        field.key.len == key_bytes.len() && field.key.of(text.as_bytes()) == key_bytes
    };

    // Fast path: fields requested in wire order resolve in O(1) without hashing.
    if let Some(field) = fields.get(visited.next)
        && is_key(field)
    {
        let at = visited.next;
        visited.insert(at);
        visited.next = at + 1;
        return Some(field.value);
    }

    let at = if fields.len() < FEW_KEYS {
        let (before, after) = fields.split_at(visited.next.min(fields.len()));
        let found = after.iter().position(is_key).map(|at| at + before.len());
        found.or_else(|| before.iter().position(is_key))?
    } else {
        let index = visited
            .index
            .get_or_insert_with(|| FieldIndex::from_fields(text, fields));
        let hash = index.hash_bytes(key_bytes);
        index.find(text, fields, key_bytes, hash)?
    };

    visited.insert(at);
    visited.next = at + 1;
    fields.get(at).map(|field| field.value)
}

/// Finds a repeated key while an object is read. A few keys are compared one
/// by one. A text can have any number, so more of them get a hash index.
#[derive(Default)]
pub(crate) struct Keys {
    index: Option<FieldIndex>,
}

impl Keys {
    /// Whether `key` is one of the keys of `fields`. The caller then adds it.
    pub(crate) fn repeats(&mut self, text: &str, fields: &[Field], key: Span) -> bool {
        let key_bytes = key.of(text.as_bytes());
        if fields.len() < FEW_KEYS {
            return fields.iter().any(|field| {
                field.key.len == key_bytes.len() && field.key.of(text.as_bytes()) == key_bytes
            });
        }
        let index = self
            .index
            .get_or_insert_with(|| FieldIndex::from_fields(text, fields));
        let hash = index.hash_bytes(key_bytes);
        if index.find(text, fields, key_bytes, hash).is_some() {
            return true;
        }
        index.insert(fields.len(), hash);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::Hasher;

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

    #[derive(Clone, Copy, Default)]
    struct CollidingSeed;

    #[derive(Default)]
    struct ConstantHasher(u64);

    impl Hasher for ConstantHasher {
        fn finish(&self) -> u64 {
            // Force heavy 64-bit hash collisions into two buckets (`0` and `1`).
            self.0 & 1
        }

        fn write(&mut self, bytes: &[u8]) {
            self.0 = bytes.first().copied().unwrap_or(0) as u64;
        }
    }

    impl BuildHasher for CollidingSeed {
        type Hasher = ConstantHasher;

        fn build_hasher(&self) -> ConstantHasher {
            ConstantHasher::default()
        }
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
    fn large_out_of_order_and_missing_fields_resolve_via_lazy_index() {
        let keys: Vec<_> = (0..1_000).map(|n| format!("field_{n:04}")).collect();
        let refs: Vec<_> = keys.iter().map(String::as_str).collect();
        let (text, fields) = fields(&refs);
        let mut visited = Visited::default();

        // In-order prefix leaves `visited.index` unallocated.
        for (at, &key) in refs.iter().enumerate().take(8) {
            assert_eq!(visit_field(&text, &fields, &mut visited, key), Some(at));
        }
        assert!(visited.index.is_none());

        // Reverse-order traversal across all remaining 992 fields + missing lookups
        // populates `visited.index` once and resolves every key accurately.
        for (at, &key) in refs.iter().enumerate().skip(8).rev() {
            assert_eq!(visit_field(&text, &fields, &mut visited, key), Some(at));
        }
        assert!(visited.index.is_some());
        for missing in ["missing_a", "field_1000", "field_9999", ""] {
            assert_eq!(visit_field(&text, &fields, &mut visited, missing), None);
        }
        assert_eq!(visited.count(), 1_000);
    }

    #[test]
    fn a_repeated_key_is_found_among_few_and_many() {
        let keys: Vec<_> = (0..300).map(|n| format!("k{n}")).collect();
        let mut names: Vec<_> = keys.iter().map(String::as_str).collect();
        for repeated in [0, 7, 15, 16, 60, 127, 299] {
            names.push(&keys[repeated]);
            let (text, fields) = fields(&names);
            let mut seen = Keys::default();
            for (at, field) in fields.iter().enumerate() {
                let known = &fields[..at];
                assert_eq!(seen.repeats(&text, known, field.key), at == 300, "{at}");
            }
            // The table can also begin with all of them.
            assert!(Keys::default().repeats(&text, &fields[..300], fields[300].key));
            names.pop();
        }
    }

    #[test]
    fn colliding_64bit_hashes_chain_and_rehash_without_false_matches() {
        let keys: Vec<_> = (0..120).map(|n| format!("c{n}")).collect();
        let refs: Vec<_> = keys.iter().map(String::as_str).collect();
        let (text, all_fields) = fields(&refs);

        let mut index = FieldIndex::from_fields_with_seed(CollidingSeed, &text, &all_fields[..16]);
        for (at, field) in all_fields.iter().enumerate().skip(16) {
            let bytes = field.key.of(text.as_bytes());
            let h = index.hash_bytes(bytes);
            assert_eq!(index.find(&text, &all_fields[..at], bytes, h), None);
            index.insert(at, h);
        }
        for (at, key) in refs.iter().enumerate() {
            let h = index.hash_bytes(key.as_bytes());
            assert_eq!(index.find(&text, &all_fields, key.as_bytes(), h), Some(at));
        }
        let absent = b"c999";
        assert_eq!(
            index.find(&text, &all_fields, absent, index.hash_bytes(absent)),
            None
        );
    }
}
