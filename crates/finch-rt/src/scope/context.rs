//! Dynamically scoped values shared by a task and the children it launches.
//!
//! A binding is immutable after publication. Capturing the head of this list
//! is sufficient at task launch. Neither a later shadowing binding nor an
//! early exit in the parent can change a child's snapshot. The last task to
//! release a snapshot owns destruction of its stored ARC claim.
//!
//! In a test the list also holds a [`Note`] for each task on the way.

use crate::batteries::input::Flag;
use std::num::NonZeroI64;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use super::origins::Note;
use crate::collections::array::ElemOps;
use crate::sched::worker::read_current_task;
use crate::sched::{Task, current_task};
use crate::stream::elem_box::{ElemBox, read_ops};

#[derive(Clone, Default)]
pub(crate) struct Snapshot(Option<Arc<Node>>);

struct Node {
    held: Held,
    previous: Snapshot,
}

enum Held {
    Value {
        /// No key is zero, so the other variant needs no word of its own.
        key: NonZeroI64,
        // ElemBox owns a single promoted claim. Serialize copying through its
        // generated retain hooks and never expose a mutable reference to Finch.
        slot: Mutex<ElemBox>,
    },
    Note(Note),
}

const _: () = {
    let value = size_of::<(i64, Mutex<ElemBox>)>();
    assert!(
        size_of::<Held>() == value,
        "a note must cost others nothing"
    );
};

impl Drop for Snapshot {
    fn drop(&mut self) {
        while let Some(head) = self.0.take() {
            // into_inner gives exactly one racing final owner the node.
            // Detach its predecessor before dropping the slot, so a deep
            // inherited chain never recurses through Arc's destructor.
            let Some(mut node) = Arc::into_inner(head) else {
                break;
            };
            self.0 = node.previous.0.take();
        }
    }
}

impl Snapshot {
    pub(crate) fn capture() -> Self {
        let copy = |task: &Task| {
            let list = task.bindings.lock().unwrap_or_else(|e| e.into_inner());
            list.clone()
        };
        read_current_task(copy).unwrap_or_default()
    }

    /// The same binding list. Equal values in separate lists do not count.
    pub(super) fn is(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    fn nodes(&self) -> impl Iterator<Item = &Node> {
        std::iter::successors(self.0.as_deref(), |node| node.previous.0.as_deref())
    }

    fn lookup(&self, wanted: i64) -> Option<&Mutex<ElemBox>> {
        self.nodes().find_map(|node| match &node.held {
            Held::Value { key, slot } if key.get() == wanted => Some(slot),
            _ => None,
        })
    }

    fn with(&self, held: Held) -> Self {
        Self(Some(Arc::new(Node {
            held,
            previous: self.clone(),
        })))
    }

    fn pushed(&self, key: NonZeroI64, slot: ElemBox) -> Self {
        let slot = Mutex::new(slot);
        self.with(Held::Value { key, slot })
    }

    fn popped(&self, wanted: i64) -> Option<Self> {
        let top = self.0.as_ref()?;
        let is_wanted = matches!(&top.held, Held::Value { key, .. } if key.get() == wanted);
        is_wanted.then(|| top.previous.clone())
    }

    /// Every note, from this task up to the test.
    pub(crate) fn notes(&self) -> impl Iterator<Item = &Note> {
        self.nodes().filter_map(|node| match &node.held {
            Held::Note(note) => Some(note),
            Held::Value { .. } => None,
        })
    }

    pub(super) fn noted(&self, note: Note) -> Self {
        self.with(Held::Note(note))
    }

    /// The list without the note on top, if there is one.
    pub(super) fn before_note(&self) -> Option<&Self> {
        let top = self.0.as_ref()?;
        matches!(top.held, Held::Note(_)).then_some(&top.previous)
    }
}

/// Release task-local claims while the task is still active. Never call
/// a release hook under the task's binding lock.
pub(crate) fn clear(task: &Task) {
    let old = std::mem::take(&mut *task.bindings.lock().unwrap_or_else(|e| e.into_inner()));
    drop(old);
}

/// How many tasks can compute at the same moment.
#[builtin("sql", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_task_cores() -> i64 {
    crate::sched::worker::with_current_worker(|runtime, _| runtime.config.worker_permits)
        .and_then(|cores| i64::try_from(cores).ok())
        .unwrap_or(1)
}

/// Keys never recycle. A binding can outlive the source wrapper in a child.
#[builtin("tasks", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_task_key() -> i64 {
    static NEXT: AtomicI64 = AtomicI64::new(1);
    NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .unwrap_or_else(|_| {
            eprintln!("finch runtime trap: exhausted scoped keys");
            std::process::abort()
        })
}

/// Begin (`begins != 0`) or end work that has to finish. This is the same hold as
/// for the `==` of a key: only what begins inside can stop the work. Calls nest.
/// Finch declares a result, but there is nothing to tell.
#[builtin("tasks", Cleanup)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_task_finish_set(begins: Flag) -> i64 {
    crate::sched::rt_key_callback_set(begins);
    0
}

/// Stop a program that uses a `tasks.Combinable` inside its own update.
/// Finch declares a result, but this never returns.
#[builtin("tasks", Cleanup, names_caller)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_task_nested_update() -> i64 {
    crate::trap::nested_update()
}

/// Copy the value while its lexical owner still holds a claim. Promotion
/// must happen before another task can acquire the new snapshot.
///
/// # Safety
/// `value` is readable for the live type described by `ops`. The caller
/// checked that the type is Send and only uses this key for that type.
// KANI: proof_task_scoped_slots
pub(crate) unsafe fn capture_slot(value: *const u8, ops: *const ElemOps) -> ElemBox {
    // SAFETY: The caller supplies the matching monomorphized descriptor.
    // KANI: proof_task_scoped_slots
    let ops = unsafe { read_ops(ops, "rt_task_bind") };
    // SAFETY: The borrowed slot remains initialized until this call returns.
    // KANI: proof_task_scoped_slots
    let mut slot = unsafe { ElemBox::from_borrowed(value, ops) };
    slot.promote();
    slot
}

/// Produce a fresh claim in a caller-owned slot for a binding or default.
///
/// # Safety
/// `fallback` and `out` are disjoint input/output slots for `ops`.
/// If present, `bound` stores one initialized value of this same type.
// KANI: proof_task_scoped_slots
pub(crate) unsafe fn read_slot(
    bound: Option<&ElemBox>,
    fallback: *const u8,
    ops: *const ElemOps,
    out: *mut u8,
) {
    if let Some(slot) = bound {
        // SAFETY: The caller guarantees the key's type matches the output.
        // KANI: proof_task_scoped_slots
        unsafe { slot.copy_into(out) };
    } else {
        // SAFETY: The caller generated this descriptor for the default value.
        // KANI: proof_task_scoped_slots
        let ops = unsafe { read_ops(ops, "rt_task_read") };
        // SAFETY: The fallback is borrowed. Move the new retain into out.
        // KANI: proof_task_scoped_slots
        unsafe { ElemBox::from_borrowed(fallback, ops).move_into(out) };
    }
}

/// Push one binding and return its key for scoped cleanup.
///
/// # Safety
/// `key` belongs to a private `Scoped<T>` and is not forgeable from Finch.
/// `value` and `ops` must satisfy `capture_slot` for that same `T`.
// KANI: proof_task_scoped_slots
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_task_bind(key: i64, value: *const u8, ops: *const ElemOps) -> i64 {
    let Some(task) = current_task() else {
        eprintln!("finch runtime trap: scoped binding outside a task");
        std::process::abort();
    };
    // SAFETY: The private compiler bridge supplies a borrowed T and T's descriptor.
    // KANI: proof_task_scoped_slots
    let slot = unsafe { capture_slot(value, ops) };
    let Some(name) = NonZeroI64::new(key) else {
        return key;
    };
    let mut stack = task.bindings.lock().unwrap_or_else(|e| e.into_inner());
    *stack = stack.pushed(name, slot);
    key
}

/// Read one binding, retaining any references in the result.
///
/// # Safety
/// Only the compiler's private scoped bridge may associate a key with
/// `T`. Inputs and output must satisfy `read_slot` for this `T`.
// KANI: proof_task_scoped_slots
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_task_read(
    key: i64,
    fallback: *const u8,
    ops: *const ElemOps,
    out: *mut u8,
) {
    let stack = Snapshot::capture();
    let slot = stack
        .lookup(key)
        .map(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()));
    // SAFETY: The key fixes the type; the snapshot pins its storage, and the
    // compiler supplies non-overlapping default and result slots.
    // KANI: proof_task_scoped_slots
    unsafe { read_slot(slot.as_deref(), fallback, ops, out) }
}

/// Pop exactly the binding acquired by this lexical scope.
#[builtin("tasks", Cleanup)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_task_pop(key: i64) -> Flag {
    let Some(task) = current_task() else { return 0 };
    let old = {
        let mut stack = task.bindings.lock().unwrap_or_else(|e| e.into_inner());
        let Some(previous) = stack.popped(key) else {
            return 0;
        };
        std::mem::replace(&mut *stack, previous)
    };
    drop(old);
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::elem_box::I64_OPS;

    #[test]
    fn deep_inherited_chain_drops_on_a_small_stack() {
        let mut snapshot = Snapshot::default();
        let depth = if cfg!(miri) { 32 } else { 32768 };
        for value in 0..depth {
            // SAFETY: The descriptor matches this live POD input.
            let slot = unsafe { capture_slot((&raw const value).cast(), &I64_OPS) };
            snapshot = snapshot.pushed(NonZeroI64::new(value + 1).unwrap(), slot);
        }
        let child = snapshot.clone();
        drop(snapshot);
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || {
                assert!(child.lookup(1).is_some());
                drop(child);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn concurrent_final_snapshot_owners_release_the_chain() {
        let mut snapshot = Snapshot::default();
        let depth = if cfg!(miri) { 16 } else { 1024 };
        for value in 0..depth {
            // SAFETY: The descriptor matches this live POD input.
            let slot = unsafe { capture_slot((&raw const value).cast(), &I64_OPS) };
            snapshot = snapshot.pushed(NonZeroI64::new(value + 1).unwrap(), slot);
        }
        let mut node = snapshot.0.as_ref().unwrap();
        while let Some(previous) = node.previous.0.as_ref() {
            node = previous;
        }
        let oldest = Arc::downgrade(node);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let child = snapshot.clone();
        let ready = barrier.clone();
        let worker = std::thread::spawn(move || {
            ready.wait();
            drop(child);
        });
        barrier.wait();
        drop(snapshot);
        worker.join().unwrap();
        assert!(oldest.upgrade().is_none());
    }

    #[test]
    fn both_words_survive_a_bound_and_default_read() {
        use crate::stream::elem_box::I64_OPS;
        let ops = ElemOps {
            elem_size: 16,
            ..I64_OPS
        };
        for input in [[-1_i64, -1], [i64::MIN, i64::MAX], [13, 31]] {
            let fallback = [73_i64, -37];
            // SAFETY: Aligned two-word POD input with no child references.
            let slot = unsafe { capture_slot(input.as_ptr().cast(), &ops) };
            for binding in [Some(&slot), None] {
                let mut result = [0_i64; 2];
                // SAFETY: The output does not alias the fallback or bound value.
                unsafe {
                    read_slot(
                        binding,
                        fallback.as_ptr().cast(),
                        &ops,
                        result.as_mut_ptr().cast(),
                    )
                };
                assert_eq!(result, if binding.is_some() { input } else { fallback });
            }
        }
    }

    #[test]
    fn nested_snapshots_restore_and_keep_independent_claims() {
        let [a, b] = [rt_task_key(), rt_task_key()].map(|key| NonZeroI64::new(key).unwrap());
        let fallback = 37_i64;
        let slot = |x: i64| {
            // SAFETY: The POD descriptor matches x.
            unsafe { capture_slot((&raw const x).cast(), &I64_OPS) }
        };
        let get = |s: &Snapshot, key: NonZeroI64| {
            let binding = s.lookup(key.get()).map(|slot| slot.lock().unwrap());
            let mut out = 0_i64;
            // SAFETY: All test bindings, defaults, and outputs use i64.
            unsafe {
                read_slot(
                    binding.as_deref(),
                    (&raw const fallback).cast(),
                    &I64_OPS,
                    (&raw mut out).cast(),
                )
            };
            out
        };
        let outer = Snapshot::default().pushed(a, slot(7));
        let child = outer.clone();
        let nested = outer.pushed(b, slot(8)).pushed(a, slot(9));
        assert_eq!(get(&nested, a), 9);
        assert_eq!(get(&nested, b), 8);
        assert!(nested.popped(b.get()).is_none());
        let restored = nested.popped(a.get()).unwrap().popped(b.get()).unwrap();
        assert_eq!(get(&restored, a), 7);
        assert_eq!(get(&restored.popped(a.get()).unwrap(), a), 37);
        drop((restored, nested, outer));
        assert_eq!(get(&child, a), 7);
        assert_eq!(get(&child, b), 37);
    }
}
