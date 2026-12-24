//! Native values that Finch code names by a number, such as a database, a
//! TLS session or a file being written. Sixteen cache-line-padded shards keep
//! lookups independent across cores. A caller that works on a value takes it
//! out or shares it through an `Arc`, so values do not wait for each other.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

const SHARD_COUNT: usize = 16;
const SHARD_MASK: usize = SHARD_COUNT - 1;
const SHARD_SHIFT: u32 = 4;
/// Highest per-shard sequence whose shifted ID `(seq << 4) | shard_idx` fits in positive `i64`.
const MAX_SEQ: i64 = i64::MAX >> SHARD_SHIFT;

struct Entries<T> {
    last: i64,
    live: BTreeMap<i64, T>,
}

#[repr(align(128))]
struct Shard<T>(Mutex<Entries<T>>);

impl<T> Shard<T> {
    const fn new() -> Self {
        Self(Mutex::new(Entries {
            last: 0,
            live: BTreeMap::new(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Entries<T>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Assigns each OS thread a preferred shard once, avoiding a shared atomic on
/// every `open` or `reserve` call.
fn current_shard() -> usize {
    static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SHARD: usize = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) & SHARD_MASK;
    }
    SHARD.with(|&s| s)
}

#[inline]
const fn make_id(seq: i64, shard_idx: usize) -> i64 {
    (seq << SHARD_SHIFT) | (shard_idx as i64)
}

#[inline]
const fn shard_for_id(id: i64) -> Option<usize> {
    if id <= 0 {
        None
    } else {
        Some((id as usize) & SHARD_MASK)
    }
}

pub(crate) struct Registry<T>([Shard<T>; SHARD_COUNT]);

#[cfg_attr(any(kani, miri), allow(dead_code))]
impl<T> Registry<T> {
    pub(crate) const fn new() -> Self {
        Self([const { Shard::new() }; SHARD_COUNT])
    }

    fn shard(&self, idx: usize) -> &Shard<T> {
        &self.0[idx & SHARD_MASK]
    }

    fn next_id_locked(entries: &mut Entries<T>, shard_idx: usize) -> Option<i64> {
        if entries.last >= MAX_SEQ {
            return None;
        }
        entries.last += 1;
        Some(make_id(entries.last, shard_idx))
    }

    /// Returns a number for a later [`Self::insert`]. Numbers are strictly
    /// positive and never used again, so a stale one names nothing.
    pub(crate) fn reserve(&self) -> Option<i64> {
        let idx = current_shard();
        let mut entries = self.shard(idx).lock();
        Self::next_id_locked(&mut entries, idx)
    }

    /// Stores a value under a new number with a single shard lock acquisition.
    /// The value comes back if there is no number left in this shard.
    pub(crate) fn open(&self, value: T) -> Result<i64, T> {
        let idx = current_shard();
        let mut entries = self.shard(idx).lock();
        match Self::next_id_locked(&mut entries, idx) {
            Some(id) => {
                let old = entries.live.insert(id, value);
                debug_assert!(old.is_none(), "two values for one number");
                Ok(id)
            }
            None => Err(value),
        }
    }

    /// Stores a value under a reserved number, or puts back a taken one.
    pub(crate) fn insert(&self, id: i64, value: T) {
        let Some(idx) = shard_for_id(id) else {
            debug_assert!(false, "registry id must be positive");
            return;
        };
        let old = self.shard(idx).lock().live.insert(id, value);
        debug_assert!(old.is_none(), "two values for one number");
    }

    pub(crate) fn take(&self, id: i64) -> Option<T> {
        let idx = shard_for_id(id)?;
        self.shard(idx).lock().live.remove(&id)
    }

    pub(crate) fn get(&self, id: i64) -> Option<T>
    where
        T: Clone,
    {
        self.read(id, T::clone)
    }

    /// Runs a short `look` under the shard lock.
    pub(crate) fn read<R>(&self, id: i64, look: impl FnOnce(&T) -> R) -> Option<R> {
        let idx = shard_for_id(id)?;
        self.shard(idx).lock().live.get(&id).map(look)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_number_names_one_value_until_it_is_taken() {
        let table = Registry::new();
        let a = table.open("a").unwrap();
        let b = table.open("b").unwrap();
        assert!(a > 0 && b > 0 && a != b);
        assert_eq!((a as usize) & SHARD_MASK, (b as usize) & SHARD_MASK);
        assert_eq!((table.get(a), table.take(a)), (Some("a"), Some("a")));
        assert_eq!((table.get(a), table.take(a)), (None, None));
        assert_eq!(table.get(0), None);
        assert_eq!(table.take(-1), None);
        table.insert(a, "back");
        let c = table.open("c").unwrap();
        assert_eq!(table.take(a), Some("back"));
        assert!(c > b);
        let idx = current_shard();
        table.shard(idx).lock().last = MAX_SEQ;
        assert_eq!(table.open("d"), Err("d"));
        assert_eq!(table.reserve(), None);
        assert_eq!(make_id(MAX_SEQ, SHARD_MASK), i64::MAX);
    }

    #[test]
    fn shards_keep_parallel_handles_distinct() {
        let table = Arc::new(Registry::new());
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let table = Arc::clone(&table);
                std::thread::spawn(move || {
                    let mut ids = Vec::new();
                    for i in 0..32 {
                        let id = table.open(t * 100 + i).unwrap();
                        assert!(id > 0);
                        ids.push((id, t * 100 + i));
                    }
                    ids
                })
            })
            .collect();
        let mut all = Vec::new();
        for h in handles {
            all.extend(h.join().unwrap());
        }
        let mut unique = std::collections::BTreeSet::new();
        for (id, expected) in all {
            assert!(unique.insert(id), "duplicate id {id}");
            assert_eq!(table.take(id), Some(expected));
        }
    }
}
