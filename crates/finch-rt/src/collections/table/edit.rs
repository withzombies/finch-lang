//! Insert, replace or remove one entry. An edit consumes the caller's claim on
//! the table and returns the claim on the result. It writes in place if that
//! claim is the only one. Otherwise it copies the entries that remain and
//! releases the claim.

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};

use super::{
    DEFAULT_SEEDS, EMPTY, Entry, MIN_CAP, OCCUPIED, Table, TableOps, capacity, free_storage,
    next_slot, should_grow,
};
use crate::arc::header::{rt_rc_dec, try_demote_unique_cow_buffer};
use crate::collections::array::with_aligned_temp;
use crate::collections::elem::{self, Transfer};

impl<O: TableOps> Table<O> {
    /// # Safety
    /// Both entries must have room for this table's key and value and must not
    /// overlap. `from` is initialized and owns nothing after a move.
    #[inline]
    // KANI: proof_dict_unique_edit
    unsafe fn transfer(&self, from: Entry, to: Entry, how: Transfer) {
        let ops = &self.meta.ops;
        // SAFETY: The caller provides matching, separate slots.
        // KANI: proof_dict_unique_edit
        unsafe {
            elem::transfer(ops.key(), from.key, to.key, 1, how);
            elem::transfer(ops.val(), from.val, to.val, 1, how);
        }
    }

    /// Fills the empty bucket `slot` and counts it.
    ///
    /// # Safety
    /// Only the caller may be able to reach this table. `slot` must be the
    /// empty bucket where `entry.key` belongs, and another one must stay
    /// empty. `entry` is as for [`Self::transfer`].
    #[inline]
    // KANI: proof_dict_insert_in_place
    unsafe fn fill(&self, slot: usize, entry: Entry, how: Transfer) {
        // SAFETY: The bucket is empty, so nothing is overwritten. It is
        // marked only after both of its slots are initialized.
        // KANI: proof_dict_insert_in_place
        unsafe {
            self.transfer(entry, self.entry(slot), how);
            *self.state(slot) = OCCUPIED;
            (*self.buf).len += 1;
        }
    }

    /// Adds an entry whose key is known to be absent, without comparing keys.
    ///
    /// # Safety
    /// As for [`Self::fill`], with any empty bucket.
    // KANI: proof_dict_shared_insert
    unsafe fn add(&self, entry: Entry, how: Transfer) {
        let cap = self.cap();
        // SAFETY: The search ends because the caller leaves a bucket empty.
        // KANI: proof_dict_shared_insert
        unsafe {
            let mut slot = self.home(entry.key);
            while *self.state(slot) == OCCUPIED {
                slot = next_slot(slot, cap);
            }
            self.fill(slot, entry, how);
        }
    }

    /// Creates the smallest table with a copy of one borrowed entry.
    ///
    /// # Safety
    /// `entry` must hold an initialized key and value for `ops`.
    // KANI: proof_table_first_entry
    pub(crate) unsafe fn singleton(ops: O, entry: Entry) -> *mut BufferHeader {
        let table = Self::allocate(MIN_CAP, ops, DEFAULT_SEEDS);
        // SAFETY: The new table has eight empty buckets and no other owner.
        // KANI: proof_table_first_entry
        unsafe { table.add(entry, Transfer::Copy) };
        table.buf
    }

    /// An empty table with the same operations and seeds.
    fn sibling(&self, cap: usize) -> Self {
        Self::allocate(cap, self.meta.ops, self.meta.shape.seeds)
    }

    /// The capacity needed to add one entry.
    fn room(&self) -> usize {
        let cap = self.cap();
        if should_grow(self.len(), cap) {
            cap * 2
        } else {
            cap
        }
    }

    /// Adds a copy of `entry` at `vacant`, consuming one claim on this table.
    /// Growth moves the entries of a table that has no other owner.
    ///
    /// # Safety
    /// The caller owns the claim. `entry` must hold an initialized key and
    /// value and may point into this table. [`Self::find`] must have
    /// returned `vacant` for its key.
    // KANI: proof_dict_shared_insert
    pub(crate) unsafe fn insert(self, vacant: usize, entry: Entry) -> *mut BufferHeader {
        // SAFETY: Only a table without other owners is changed. The new entry
        // is copied before the old table is given up, so a value that points
        // into it is still valid. The larger table has an empty bucket left.
        // KANI: proof_dict_shared_insert
        unsafe {
            let unique = try_demote_unique_cow_buffer(self.buf);
            let room = self.room();
            if unique && room == self.cap() {
                self.fill(vacant, entry, Transfer::Copy);
                return self.buf;
            }
            let next = self.sibling(room);
            let how = if unique {
                Transfer::Move
            } else {
                Transfer::Copy
            };
            self.for_each(|old| next.add(old, how));
            next.add(entry, Transfer::Copy);
            if unique {
                free_storage::<O>(self.buf.cast());
            } else {
                rt_rc_dec(self.buf.cast());
            }
            next.buf
        }
    }

    /// Stores a copy of `val` in the occupied bucket `slot`, consuming one
    /// claim on this table. The stored key stays.
    ///
    /// # Safety
    /// The caller owns the claim. `slot` must be occupied, and `val` must
    /// hold an initialized value, which may be the one in that bucket.
    // KANI: proof_dict_replace_children
    pub(crate) unsafe fn replace(self, slot: usize, val: *const u8) -> *mut BufferHeader {
        // SAFETY: Only a table without other owners is changed. A copy
        // takes every entry, with the new value in place of the old one.
        // KANI: proof_dict_replace_children
        unsafe {
            if try_demote_unique_cow_buffer(self.buf) {
                elem::replace(self.meta.ops.val(), self.entry(slot).val, val);
                return self.buf;
            }
            let next = self.sibling(self.room());
            self.all(|at, mut entry| {
                if at == slot {
                    entry.val = val.cast_mut();
                }
                next.add(entry, Transfer::Copy);
                true
            });
            rt_rc_dec(self.buf.cast());
            next.buf
        }
    }

    /// Removes `key`, consuming one claim on this table. If the key is absent
    /// the result is this table. If it was the last one, the result is null.
    ///
    /// # Safety
    /// The caller owns the claim. `key` must point to an initialized key and
    /// may point into this table.
    // KANI: proof_dict_unique_edit
    pub(crate) unsafe fn remove(self, key: *const u8) -> *mut BufferHeader {
        let last = self.len() == 1;
        // SAFETY: Only a table without other owners is changed or freed.
        // Otherwise the remaining entries are copied before the claim that
        // keeps their source alive is released.
        // KANI: proof_dict_unique_edit
        unsafe {
            let Ok(found) = self.find(key) else {
                return self.buf;
            };
            if try_demote_unique_cow_buffer(self.buf) {
                self.take_out(found);
                if !last {
                    return self.buf;
                }
                free_storage::<O>(self.buf.cast());
                return EMPTY_BUFFER_HANDLE;
            }
            let rest = if last {
                EMPTY_BUFFER_HANDLE
            } else {
                let next = self.sibling(capacity::<O>(self.len() - 1));
                self.all(|slot, entry| {
                    if slot != found {
                        next.add(entry, Transfer::Copy);
                    }
                    true
                });
                next.buf
            };
            rt_rc_dec(self.buf.cast());
            rest
        }
    }

    /// Releases the entry at `slot` after the table is complete again,
    /// because the release can run a user hook.
    ///
    /// # Safety
    /// Only the caller may be able to reach this table. `slot` must be
    /// occupied.
    // KANI: proof_dict_unique_edit
    unsafe fn take_out(&self, slot: usize) {
        let ops = &self.meta.ops;
        let (key, val) = (ops.key(), ops.val());
        // SAFETY: The temporary slots own the entry once its bucket is closed.
        // KANI: proof_dict_unique_edit
        unsafe {
            with_aligned_temp(key.elem_size, key.elem_align, |k| {
                with_aligned_temp(val.elem_size, val.elem_align, |v| {
                    let removed = Entry { key: k, val: v };
                    self.transfer(self.entry(slot), removed, Transfer::Move);
                    self.close_gap(slot);
                    self.release(removed);
                });
            });
        }
    }

    /// Empties the bucket `hole`, whose entry has been moved out. Each entry
    /// that was pushed past the hole moves back, so that no search for it
    /// stops too early.
    ///
    /// # Safety
    /// As for [`Self::take_out`].
    // KANI: proof_dict_unique_edit
    pub(crate) unsafe fn close_gap(&self, mut hole: usize) {
        let cap = self.cap();
        let mask = cap - 1;
        // SAFETY: Every slot is below `cap`. An entry moves only into the
        // hole, which owns nothing, and leaves the next hole behind.
        // KANI: proof_dict_unique_edit
        unsafe {
            let mut slot = next_slot(hole, cap);
            while *self.state(slot) == OCCUPIED {
                let entry = self.entry(slot);
                let home = self.home(entry.key);
                if (hole.wrapping_sub(home) & mask) < (slot.wrapping_sub(home) & mask) {
                    self.transfer(entry, self.entry(hole), Transfer::Move);
                    hole = slot;
                }
                slot = next_slot(slot, cap);
            }
            *self.state(hole) = EMPTY;
            (*self.buf).len -= 1;
        }
    }
}
