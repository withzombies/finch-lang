//! Two keys cover the largest symbolic graph. Keep the collector's indexing
//! and swap-removal logic intact while excluding host hash seeding, SIMD
//! probing and resizing. Exceeding this bound is a failed assertion.
//! Native and Miri collection always use the real standard map.

#[derive(Debug)]
pub(crate) struct Map<K, V>(Option<(K, V)>, Option<(K, V)>);

pub(crate) enum Entry<'a, K, V> {
    Vacant(Vacant<'a, K, V>),
    Occupied(&'a mut V),
}

pub(crate) struct Vacant<'a, K, V>(&'a mut Option<(K, V)>, K);

impl<'a, K, V> Vacant<'a, K, V> {
    pub(crate) fn insert(self, value: V) -> &'a mut V {
        &mut self.0.insert((self.1, value)).1
    }
}

impl<'a, K, V: Default> Entry<'a, K, V> {
    pub(crate) fn or_default(self) -> &'a mut V {
        match self {
            Entry::Vacant(slot) => slot.insert(V::default()),
            Entry::Occupied(value) => value,
        }
    }
}

impl<K: Eq, V> Default for Map<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq, V> Map<K, V> {
    pub(crate) const fn new() -> Self {
        Self(None, None)
    }

    fn position(&self, key: &K) -> Option<usize> {
        if matches!(&self.0, Some((k, _)) if k == key) {
            Some(0)
        } else if matches!(&self.1, Some((k, _)) if k == key) {
            Some(1)
        } else {
            None
        }
    }

    pub(crate) fn entry(&mut self, key: K) -> Entry<'_, K, V> {
        let i = self
            .position(&key)
            .unwrap_or_else(|| usize::from(self.0.is_some()));
        let slot = if i == 0 { &mut self.0 } else { &mut self.1 };
        match slot {
            Some((found, value)) => {
                assert!(found == &key, "symbolic graph exceeded two keys");
                Entry::Occupied(value)
            }
            slot @ None => Entry::Vacant(Vacant(slot, key)),
        }
    }

    pub(crate) fn insert(&mut self, key: K, value: V) -> Option<V> {
        match self.entry(key) {
            Entry::Occupied(slot) => Some(core::mem::replace(slot, value)),
            Entry::Vacant(slot) => {
                slot.insert(value);
                None
            }
        }
    }

    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        let slot = if self.position(key)? == 0 {
            &self.0
        } else {
            &self.1
        };
        slot.as_ref().map(|(_, v)| v)
    }

    pub(crate) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let slot = if self.position(key)? == 0 {
            &mut self.0
        } else {
            &mut self.1
        };
        slot.as_mut().map(|(_, v)| v)
    }

    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        let slot = if self.position(key)? == 0 {
            &mut self.0
        } else {
            &mut self.1
        };
        slot.take().map(|(_, v)| v)
    }

    pub(crate) fn contains_key(&self, key: &K) -> bool {
        self.position(key).is_some()
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::new();
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        let mut filter = |slot: &mut Option<(K, V)>| {
            if let Some((k, v)) = slot
                && !keep(k, v)
            {
                *slot = None;
            }
        };
        filter(&mut self.0);
        filter(&mut self.1);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.into_iter()
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    #[cfg(kani)]
    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        let slots = [&mut self.0, &mut self.1];
        slots.into_iter().flatten().map(|(k, v)| (&*k, v))
    }

    #[cfg(kani)]
    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.iter_mut().map(|(_, v)| v)
    }

    pub(crate) fn len(&self) -> usize {
        usize::from(self.0.is_some()) + usize::from(self.1.is_some())
    }
}

type PairIter<V> = std::iter::Chain<std::option::IntoIter<V>, std::option::IntoIter<V>>;

impl<'a, K, V> IntoIterator for &'a Map<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = PairIter<Self::Item>;
    fn into_iter(self) -> Self::IntoIter {
        let first = self.0.as_ref().map(|(k, v)| (k, v));
        let second = self.1.as_ref().map(|(k, v)| (k, v));
        first.into_iter().chain(second)
    }
}

impl<'a, K, V> IntoIterator for &'a mut Map<K, V> {
    type Item = (&'a K, &'a mut V);
    type IntoIter = PairIter<Self::Item>;
    fn into_iter(self) -> Self::IntoIter {
        let first = self.0.as_mut().map(|(k, v)| (&*k, v));
        let second = self.1.as_mut().map(|(k, v)| (&*k, v));
        first.into_iter().chain(second)
    }
}

impl<K, V> IntoIterator for Map<K, V> {
    type Item = (K, V);
    type IntoIter = PairIter<Self::Item>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter().chain(self.1)
    }
}

pub(crate) struct Set<K>(Map<K, ()>);

impl<K: Eq> Default for Set<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq> Set<K> {
    pub(crate) fn new() -> Self {
        Self(Map::new())
    }
    pub(crate) fn insert(&mut self, key: K) -> bool {
        self.0.insert(key, ()).is_none()
    }
    pub(crate) fn contains(&self, key: &K) -> bool {
        self.0.contains_key(key)
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<K> IntoIterator for Set<K> {
    type Item = K;
    type IntoIter = std::iter::Chain<
        std::iter::Map<std::option::IntoIter<(K, ())>, fn((K, ())) -> K>,
        std::iter::Map<std::option::IntoIter<(K, ())>, fn((K, ())) -> K>,
    >;
    fn into_iter(self) -> Self::IntoIter {
        let key: fn((K, ())) -> K = |(key, ())| key;
        let Map(first, second) = self.0;
        first
            .into_iter()
            .map(key)
            .chain(second.into_iter().map(key))
    }
}

impl<K: Eq> FromIterator<K> for Set<K> {
    fn from_iter<I: IntoIterator<Item = K>>(iter: I) -> Self {
        let mut result = Self::new();
        for key in iter {
            result.insert(key);
        }
        result
    }
}

#[test]
fn graph_counts_and_removal_agree_with_std() {
    use std::collections::{HashMap, HashSet};
    for keys in [[4, 3, 4], [3, 4, 4], [4, 4, 3], [3, 3, 3]] {
        let mut seen = Set::new();
        let mut native = HashSet::new();
        let pinned: Set<_> = keys.iter().copied().collect();
        let mut counts = Map::<_, usize>::new();
        let mut expected = HashMap::<_, usize>::new();
        for k in keys {
            assert_eq!(seen.insert(k), native.insert(k));
            *counts.entry(k).or_default() += 1;
            *expected.entry(k).or_default() += 1;
        }
        for k in 2..=4 {
            assert_eq!(pinned.contains(&k), native.contains(&k));
        }
        let index: Map<_, _> = {
            let mut index = Map::new();
            for key in keys {
                index.insert(key, ());
            }
            index
        };
        assert_eq!(index.keys().copied().collect::<HashSet<_>>(), native);
        assert!(!seen.is_empty() && Set::<usize>::new().is_empty());
        assert_eq!(seen.into_iter().collect::<HashSet<_>>(), native);
        assert_eq!(counts.values().copied().sum::<usize>(), keys.len());
        for (&key, value) in &mut counts {
            *value += key;
        }
        for (&key, value) in &mut expected {
            *value += key;
        }
        for (&key, value) in &counts {
            assert_eq!(Some(value), expected.get(&key));
        }
        counts.retain(|key, v| *v - *key == 1);
        expected.retain(|key, v| *v - *key == 1);
        assert_eq!(counts.is_empty(), expected.is_empty());
        assert_eq!(counts.into_iter().collect::<HashMap<_, _>>(), expected);
    }
}

#[test]
fn cycle_index_agrees_with_std_through_replacement_and_reuse() {
    use std::collections::{HashMap, hash_map};

    // Exhaustive sequences of four operations on two distinct keys.
    // The smaller Miri run checks vacancy and reuse without dominating smoke.
    let rounds = if cfg!(miri) { 2 } else { 4 };
    for mut program in 0..9usize.pow(rounds) {
        let mut bounded = Map::new();
        let mut native = HashMap::new();
        for value in 0..rounds {
            let op = program % 9;
            program /= 9;
            let key = [0, usize::MAX][op % 2];
            match op / 2 {
                0 => assert_eq!(bounded.insert(key, value), native.insert(key, value)),
                1 => assert_eq!(bounded.remove(&key), native.remove(&key)),
                2 => {
                    if let Entry::Vacant(slot) = bounded.entry(key) {
                        slot.insert(value);
                    }
                    if let hash_map::Entry::Vacant(slot) = native.entry(key) {
                        slot.insert(value);
                    }
                }
                3 => {
                    if let Some(v) = bounded.get_mut(&key) {
                        *v += 1;
                    }
                    if let Some(v) = native.get_mut(&key) {
                        *v += 1;
                    }
                }
                _ => {
                    bounded.clear();
                    native.clear();
                }
            }
            assert_eq!(bounded.len(), native.len());
            for k in [0, usize::MAX] {
                assert_eq!(bounded.get(&k), native.get(&k));
                assert_eq!(bounded.contains_key(&k), native.contains_key(&k));
            }
        }
    }
}
