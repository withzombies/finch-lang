//! Native values that Finch code names by a number, such as a database, a
//! TLS session or a file being written. The lock covers only the lookup. A
//! caller that works on a value takes it out or shares it through an `Arc`,
//! so values do not wait for each other.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

struct Entries<T> {
    last: i64,
    live: BTreeMap<i64, T>,
}

pub(crate) struct Registry<T>(Mutex<Entries<T>>);

#[cfg_attr(any(kani, miri), allow(dead_code))]
impl<T> Registry<T> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(Entries {
            last: 0,
            live: BTreeMap::new(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Entries<T>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns a number for a later [`Self::insert`]. Numbers start at one
    /// and are never used again, so a stale one names nothing.
    pub(crate) fn reserve(&self) -> Option<i64> {
        let mut entries = self.lock();
        entries.last = entries.last.checked_add(1)?;
        Some(entries.last)
    }

    /// Stores a value under a new number. The value comes back if there is
    /// no number left.
    pub(crate) fn open(&self, value: T) -> Result<i64, T> {
        match self.reserve() {
            Some(id) => {
                self.insert(id, value);
                Ok(id)
            }
            None => Err(value),
        }
    }

    /// Stores a value under a reserved number, or puts back a taken one.
    pub(crate) fn insert(&self, id: i64, value: T) {
        let old = self.lock().live.insert(id, value);
        debug_assert!(old.is_none(), "two values for one number");
    }

    pub(crate) fn take(&self, id: i64) -> Option<T> {
        self.lock().live.remove(&id)
    }

    pub(crate) fn get(&self, id: i64) -> Option<T>
    where
        T: Clone,
    {
        self.read(id, T::clone)
    }

    /// Runs a short `look` under the lock.
    pub(crate) fn read<R>(&self, id: i64, look: impl FnOnce(&T) -> R) -> Option<R> {
        self.lock().live.get(&id).map(look)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_names_one_value_until_it_is_taken() {
        let table = Registry::new();
        assert_eq!((table.open("a"), table.open("b")), (Ok(1), Ok(2)));
        assert_eq!((table.get(1), table.take(1)), (Some("a"), Some("a")));
        assert_eq!((table.get(1), table.take(1)), (None, None));
        table.insert(1, "back");
        assert_eq!((table.take(1), table.open("c")), (Some("back"), Ok(3)));
        table.lock().last = i64::MAX;
        assert_eq!(table.open("d"), Err("d"));
    }
}
