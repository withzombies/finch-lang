//! Insert, replace or remove one entry. An edit consumes the caller's claim on
//! the table and returns the claim on the result. It writes in place if that
//! claim is the only one. Otherwise it copies the entries that remain and
//! releases the claim.

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};

use super::{
    EMPTY, Entry, MIN_CAP, OCCUPIED, Table, TableOps, capacity, free_storage, next_slot,
    should_grow,
};
use crate::arc::header::{
    admits_child, keep_mode, rt_rc_dec, share_child, try_edit_unique_cow_buffer,
};
use crate::collections::array::{ElemOps, with_aligned_temp};
use crate::collections::copies;
use crate::collections::elem::{self, Transfer};

/// How many times larger than needed a table must be to get rid of it. The
/// removals before that pay for moving the remaining entries.
const SPARSE: usize = 4;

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
            let ops = &self.meta.ops;
            debug_assert!(admits_child(self.buf, entry.key, ops.key()));
            debug_assert!(admits_child(self.buf, entry.val, ops.val()));
            self.transfer(entry, self.entry(slot), how);
            *self.state(slot) = OCCUPIED;
            (*self.buf).len += 1;
        }
    }

    /// Adds an entry whose key is known to be absent, without comparing keys.
    ///
    /// # Safety
    /// As for [`Self::fill`], with any empty bucket.
    // KANI: proof_table_growth
    pub(crate) unsafe fn add(&self, entry: Entry, how: Transfer) {
        let cap = self.cap();
        // SAFETY: The search ends because the caller leaves a bucket empty.
        // KANI: proof_table_growth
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
        let table = Self::allocate(MIN_CAP, ops);
        // SAFETY: The new table has eight empty buckets and no other owner.
        // KANI: proof_table_first_entry
        unsafe { table.add(entry, Transfer::Copy) };
        table.buf
    }

    /// An empty table with the same operations.
    fn sibling(&self, cap: usize) -> Self {
        Self::allocate(cap, self.meta.ops)
    }

    /// A table of another capacity with the entries of this one.
    ///
    /// # Safety
    /// All entries must leave a bucket of the new table empty. After a move
    /// this table no longer owns them.
    // KANI: proof_table_growth
    unsafe fn resized(&self, cap: usize, how: Transfer) -> Self {
        let next = self.sibling(cap);
        // SAFETY: Only this function can reach the new table yet.
        // KANI: proof_table_growth
        self.all(|_, entry| unsafe {
            next.add(entry, how);
            true
        });
        next
    }

    /// The capacity for `len` entries, if this table is much too large for
    /// them.
    fn sparse(&self, len: usize) -> Option<usize> {
        if self.cap() <= MIN_CAP {
            return None;
        }
        let cap = capacity::<O>(len);
        (self.cap() / SPARSE >= cap).then_some(cap)
    }

    /// Whether the caller can change this table in place. A shared one stays
    /// shared.
    ///
    /// # Safety
    /// The caller owns the claim.
    #[inline]
    // KANI: proof_dict_unique_edit
    pub(crate) unsafe fn can_edit(&self) -> bool {
        let counted = |ops: &ElemOps| ops.retain.is_some();
        let ops = &self.meta.ops;
        // SAFETY: The caller owns the claim. The metadata describes the entries.
        // KANI: proof_dict_unique_edit
        unsafe { try_edit_unique_cow_buffer(self.buf, counted(ops.key()) || counted(ops.val())) }
    }

    /// Moves the entries of a sparse table to a small one, so that a reader
    /// need not visit all the empty buckets. The result has the claim.
    ///
    /// # Safety
    /// The caller owns the claim.
    // KANI: proof_table_compact
    pub(crate) unsafe fn compact(self) -> *mut BufferHeader {
        let Some(cap) = self.sparse(self.len()) else {
            return self.buf;
        };
        // SAFETY: Only a table without other owners is emptied and freed.
        // KANI: proof_table_compact
        unsafe {
            if !self.can_edit() {
                return self.buf;
            }
            let next = self.resized(cap, Transfer::Move);
            keep_mode(self.buf, next.buf);
            free_storage::<O>(self.buf.cast());
            next.buf
        }
    }

    /// The capacity needed to add one entry. A larger table also gets room
    /// for half of the `more` entries that may follow, since some of them can
    /// be present already.
    fn room(&self, more: usize) -> usize {
        let (len, cap) = (self.len(), self.cap());
        if should_grow(len, cap) {
            capacity::<O>(len + 1 + more / 2).max(cap * 2)
        } else {
            cap
        }
    }

    /// Adds a copy of `entry` at `vacant`, consuming one claim on this table.
    /// Growth moves the entries of a table that has no other owner. `more`
    /// is how many insertions the caller still expects.
    ///
    /// # Safety
    /// The caller owns the claim. `entry` must hold an initialized key and
    /// value and may point into this table. [`Self::find`] must have
    /// returned `vacant` for its key.
    // KANI: proof_dict_shared_insert
    pub(crate) unsafe fn insert(
        self,
        vacant: usize,
        entry: Entry,
        more: usize,
    ) -> *mut BufferHeader {
        // SAFETY: Only a table without other owners is changed. The new entry
        // is copied before the old table is given up, so a value that points
        // into it is still valid. The larger table has an empty bucket left.
        // KANI: proof_dict_shared_insert
        unsafe {
            let unique = self.can_edit();
            if unique {
                share_child(self.buf, entry.key, self.meta.ops.key());
                share_child(self.buf, entry.val, self.meta.ops.val());
            }
            let room = self.room(more);
            if room == self.cap() {
                let to = if unique { self } else { duplicate(&self, None) };
                to.fill(vacant, entry, Transfer::Copy);
                if !unique {
                    rt_rc_dec(self.buf.cast());
                }
                return to.buf;
            }
            let how = if unique {
                Transfer::Move
            } else {
                Transfer::Copy
            };
            let next = self.resized(room, how);
            next.add(entry, Transfer::Copy);
            if !unique {
                copies::record(self.len());
            }
            if unique {
                keep_mode(self.buf, next.buf);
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
    // KANI: proof_table_edit_claims
    pub(crate) unsafe fn replace(self, slot: usize, val: *const u8) -> *mut BufferHeader {
        // SAFETY: Only a table without other owners is changed. A copy
        // takes every entry, with the new value in place of the old one.
        // KANI: proof_table_edit_claims
        unsafe {
            if self.can_edit() {
                share_child(self.buf, val, self.meta.ops.val());
                debug_assert!(admits_child(self.buf, val, self.meta.ops.val()));
                elem::replace(self.meta.ops.val(), self.entry(slot).val, val);
                return self.buf;
            }
            let next = duplicate(&self, Some(slot));
            next.add(
                Entry {
                    key: self.entry(slot).key,
                    val: val.cast_mut(),
                },
                Transfer::Copy,
            );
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
    // KANI: proof_table_edit_claims
    pub(crate) unsafe fn remove(self, key: *const u8) -> *mut BufferHeader {
        // SAFETY: The caller owns the claim and supplies an initialized key.
        // KANI: proof_table_edit_claims
        unsafe {
            let Ok(found) = self.find(key) else {
                return self.buf;
            };
            self.remove_at(found)
        }
    }

    /// Removes the occupied bucket `found`, consuming one claim on this table.
    /// If it was the last entry, the result is null.
    ///
    /// # Safety
    /// The caller owns the claim and `found` must be an occupied bucket in this table.
    // KANI: proof_table_edit_claims
    pub(crate) unsafe fn remove_at(self, found: usize) -> *mut BufferHeader {
        let last = self.len() == 1;
        // SAFETY: Only a table without other owners is changed or freed.
        // Otherwise the remaining entries are copied before the claim that
        // keeps their source alive is released.
        // KANI: proof_table_edit_claims
        unsafe {
            if self.can_edit() {
                self.take_out(found);
                if !last {
                    return self.buf;
                }
                free_storage::<O>(self.buf.cast());
                return EMPTY_BUFFER_HANDLE;
            }
            let rest = if last {
                EMPTY_BUFFER_HANDLE
            } else if let Some(cap) = self.sparse(self.len() - 1) {
                copies::record(self.len() - 1);
                let next = self.sibling(cap);
                self.all(|slot, entry| {
                    if slot != found {
                        next.add(entry, Transfer::Copy);
                    }
                    true
                });
                next.buf
            } else {
                duplicate(&self, Some(found)).buf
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
    // KANI: proof_table_edit_claims
    unsafe fn take_out(&self, slot: usize) {
        let ops = &self.meta.ops;
        let (key, val) = (ops.key(), ops.val());
        // SAFETY: The temporary slots own the entry once its bucket is closed.
        // KANI: proof_table_edit_claims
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

/// A copy with the same capacity and seeds. Every entry stays in its bucket,
/// so no key is hashed. The bucket `except` is empty in the copy.
// KANI: proof_table_edit_claims
pub(crate) fn duplicate<O: TableOps>(table: &Table<O>, except: Option<usize>) -> Table<O> {
    let cap = table.cap();
    let next = Table::allocate_with(cap, table.meta.ops, table.meta.shape.seeds);
    let ops = &table.meta.ops;
    let retains = ops.key().retain.is_some() || ops.val().retain.is_some();
    // SAFETY: Both tables have the same capacity. Only this function can
    // reach the copy. Its entries get their own claims, and the bytes of the
    // exception own nothing before its bucket is emptied.
    // KANI: proof_table_edit_claims
    unsafe {
        let (from, to) = (table.entry(0), next.entry(0));
        for slot in 0..cap {
            *next.state(slot) = *table.state(slot);
        }
        elem::transfer(ops.key(), from.key, to.key, cap, Transfer::Move);
        elem::transfer(ops.val(), from.val, to.val, cap, Transfer::Move);
        (*next.buf).len = table.len();
        if retains {
            next.all(|slot, entry| {
                if except != Some(slot) {
                    elem::retain(ops.key(), entry.key);
                    elem::retain(ops.val(), entry.val);
                }
                true
            });
        }
        if let Some(slot) = except {
            next.close_gap(slot);
        }
        copies::record((*next.buf).len);
    }
    next
}
