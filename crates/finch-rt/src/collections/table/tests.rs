//! Tables with different seeds, and the order in which entries are visited.
#![cfg(test)]

use std::cell::Cell;

use super::*;
use crate::arc::header::rt_rc_dec;
use crate::collections::keys::{rt_key_eq_i64, rt_key_hash_i64};
use crate::collections::set::{
    SetOps, rt_set_contains, rt_set_insert, rt_set_is_subset, rt_set_len, rt_set_union, set_ops_i64,
};

thread_local! {
    static COMPARED: Cell<usize> = const { Cell::new(0) };
}

/// Every step of a search over occupied buckets compares one key.
// SAFETY: The table passes the addresses of two of its keys.
// KANI: proof_dict_scalar_key_adapters
unsafe extern "C" fn counting_eq(lhs: *const u8, rhs: *const u8) -> bool {
    COMPARED.set(COMPARED.get() + 1);
    // SAFETY: The table passes two of its keys.
    // KANI: proof_dict_scalar_key_adapters
    unsafe { rt_key_eq_i64(lhs, rhs) }
}

fn counted() -> SetOps {
    SetOps {
        eq: counting_eq,
        ..set_ops_i64()
    }
}

/// A set that owns its claim.
struct Owned(*mut BufferHeader);

impl Owned {
    fn insert(&mut self, key: i64) {
        // SAFETY: The set gives its claim to the call and takes the new one.
        // KANI: proof_set_unique_edit
        self.0 = unsafe { rt_set_insert(self.0, (&raw const key).cast(), &counted()) };
    }

    fn of(keys: impl IntoIterator<Item = i64>) -> Self {
        let mut set = Self(EMPTY_BUFFER_HANDLE);
        keys.into_iter().for_each(|key| set.insert(key));
        set
    }

    /// Three keys in a table with seeds of its own.
    fn seeded(cap: usize, seeds: [u64; 2], keys: &[i64]) -> Self {
        let table = Table::allocate_with(cap, counted(), seeds);
        for key in keys {
            let entry = Entry::borrowed((&raw const *key).cast(), core::ptr::dangling());
            // SAFETY: Nobody else has the table, and it stays half empty.
            // KANI: proof_table_growth
            unsafe { table.add(entry, Transfer::Copy) };
        }
        Self(table.buf)
    }

    fn table(&self) -> Table<SetOps> {
        // SAFETY: The set is live and not empty.
        // KANI: proof_dict_lookup_wrappers
        unsafe { Table::open(self.0) }.expect("a set with elements")
    }

    fn keys(&self) -> Vec<i64> {
        let mut keys = Vec::new();
        // SAFETY: An occupied bucket holds an `i64`.
        // KANI: proof_set_iteration
        self.table()
            .for_each(|entry| keys.push(unsafe { *entry.key.cast::<i64>() }));
        keys
    }

    fn sorted(&self) -> Vec<i64> {
        let mut keys = self.keys();
        keys.sort_unstable();
        keys
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: The set owns one claim, or is null.
        // KANI: proof_set_unique_edit
        unsafe { rt_rc_dec(self.0.cast()) };
    }
}

#[test]
fn blocks_visit_every_bucket_once() {
    for cap in [8, 16, 64, 128, 1024, 1 << 14] {
        let mut seen = vec![0; cap];
        for bucket in blocks(cap).flatten().filter(|bucket| *bucket < cap) {
            seen[bucket] += 1;
        }
        assert!(seen.iter().all(|count| *count == 1), "{cap} buckets");
    }
}

/// Adding the keys of one set to another in their own order must stay linear,
/// for each pair of capacities and also if the target is half full before.
#[test]
fn a_loop_over_one_table_fills_another_in_linear_time() {
    const COUNT: i64 = if cfg!(miri) { 300 } else { 90_000 };
    for before in [0, COUNT / 4, COUNT / 2, COUNT - COUNT / 8, COUNT, COUNT * 2] {
        for size in [COUNT / 3, COUNT * 2 / 3, COUNT, COUNT + COUNT / 15] {
            let from = Owned::of(0..size);
            let mut to = Owned::of((0..before).map(|key| -1 - key));
            COMPARED.set(0);
            from.keys().into_iter().for_each(|key| to.insert(key));
            let steps = COMPARED.get() / size as usize;
            assert!(
                steps < 40,
                "{size} keys into {before}: {steps} steps for each"
            );
            assert_eq!(to.keys().len(), (before + size) as usize);

            // The same with the operation of the library.
            let base = Owned::of((0..before).map(|key| -1 - key));
            COMPARED.set(0);
            // SAFETY: The first claim moves into the call. The second is lent.
            // KANI: proof_set_union
            let joined = Owned(unsafe { rt_set_union(base.0, from.0) });
            core::mem::forget(base);
            let steps = COMPARED.get() / size as usize;
            assert!(steps < 40, "union of {size} and {before}: {steps} steps");
            assert_eq!(joined.keys().len(), (before + size) as usize);
        }
    }
}

#[test]
fn tables_with_different_seeds_work_together() {
    let keys: Vec<i64> = (0..48).collect();
    let left = Owned::seeded(64, [1, 2], &keys);
    let right = Owned::seeded(128, [3, 4], &keys);
    assert_ne!(left.keys(), right.keys(), "the seeds give two orders");
    // SAFETY: Both sets are live and only read.
    // KANI: proof_set_relations
    unsafe {
        assert!(rt_set_is_subset(left.0, right.0));
        assert!(rt_set_is_subset(right.0, left.0));
    }

    // A copy keeps its buckets and so must keep the seeds of its source.
    let copy = Owned(edit::duplicate(&left.table(), None).buf);
    assert_eq!(copy.keys(), left.keys());
    for key in 0_i64..60 {
        // SAFETY: The set is live and `key` has its element type.
        // KANI: proof_set_relations
        let found = unsafe { rt_set_contains(copy.0, (&raw const key).cast()) };
        assert_eq!(found, key < 48);
    }

    // Growth takes the seeds of the program.
    let mut grown = copy;
    (48..60).for_each(|key| grown.insert(key));
    assert_eq!(grown.table().meta.shape.seeds, seed::for_table(128));
    assert_eq!(grown.sorted(), (0..60).collect::<Vec<_>>());

    let more = Owned::seeded(16, [5, 6], &[1, 100, 101]);
    // SAFETY: The first claim moves into the call. The second is lent.
    // KANI: proof_set_union
    let joined = Owned(unsafe { rt_set_union(grown.0, more.0) });
    core::mem::forget(grown);
    // SAFETY: The set is live.
    // KANI: proof_set_reserve
    assert_eq!(unsafe { rt_set_len(joined.0) }, 62);
}

/// The hash callback gets the seeds of the table and not those of the program.
#[test]
fn a_search_uses_the_seeds_of_its_table() {
    let key = 7_i64;
    let set = Owned::seeded(1024, [11, 12], &[key]);
    // SAFETY: `key` is an `i64`.
    // KANI: proof_dict_scalar_key_adapters
    let hash = unsafe { rt_key_hash_i64((&raw const key).cast(), 11, 12) };
    // SAFETY: The table is live and has this key type.
    // KANI: proof_dict_lookup_wrappers
    let slot = unsafe { set.table().find((&raw const key).cast()) };
    assert_eq!(slot, Ok(hash as usize & 1023));
}
