//! One target can be registered at a time. A second live key is a proof
//! failure, not a collision. An expired block outside the table can still
//! have outstanding slots. No hashing, OS locks or concurrent scheduling
//! are modeled. The callbacks run while this shard is exclusively borrowed.

use core::cell::{RefCell, RefMut};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering::Relaxed};

use finch_abi::ObjHeader;

use crate::arc::weak::{Registered, WeakControlBlock};

pub(crate) type StateGuard<'a, T> = RefMut<'a, T>;
pub(crate) struct StateLock<T>(RefCell<T>);

// SAFETY: A harness has a single thread. The gate of the actor search keeps
// its locks in a static object.
unsafe impl<T: Send> Sync for StateLock<T> {}

impl<T> StateLock<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self(RefCell::new(value))
    }

    pub(crate) fn lock(&self) -> std::sync::LockResult<RefMut<'_, T>> {
        Ok(self.0.borrow_mut())
    }

    pub(crate) fn try_lock(&self) -> std::sync::TryLockResult<RefMut<'_, T>> {
        self.0
            .try_borrow_mut()
            .map_err(|_| std::sync::TryLockError::WouldBlock)
    }
}

// Keep the shard state in one allocation. A standalone zero-valued
// atomic must not share the backing object of a constant in the solver.
struct Registry {
    key: AtomicUsize,
    block: AtomicPtr<WeakControlBlock>,
    target: AtomicPtr<ObjHeader>,
    actor: AtomicBool,
    noted: AtomicBool,
    locked: AtomicBool,
    drops: AtomicUsize,
}

static STATE: Registry = Registry {
    key: AtomicUsize::new(0),
    block: AtomicPtr::new(null_mut()),
    target: AtomicPtr::new(null_mut()),
    actor: AtomicBool::new(false),
    noted: AtomicBool::new(false),
    locked: AtomicBool::new(false),
    drops: AtomicUsize::new(0),
};

// Count real StateLock destruction so forgetting the owning Box cannot
// pass just by decrementing the live-block counter. Native Miri checks
// the actual allocator independently.
impl<T> Drop for StateLock<T> {
    fn drop(&mut self) {
        assert!(
            self.0.try_borrow_mut().is_ok(),
            "drop requires the target lock to be free"
        );
        STATE.drops.fetch_add(1, Relaxed);
    }
}

pub(super) fn start() {
    STATE.key.store(0, Relaxed);
    STATE.block.store(null_mut(), Relaxed);
    STATE.target.store(null_mut(), Relaxed);
    STATE.actor.store(false, Relaxed);
    STATE.noted.store(false, Relaxed);
    STATE.locked.store(false, Relaxed);
    STATE.drops.store(0, Relaxed);
}

pub(super) fn drops() -> usize {
    STATE.drops.load(Relaxed)
}

struct Shard;

impl Shard {
    fn acquire() -> Self {
        assert!(
            !STATE.locked.swap(true, Relaxed),
            "nested registry operation"
        );
        Self
    }
}

impl Drop for Shard {
    fn drop(&mut self) {
        STATE.locked.store(false, Relaxed);
    }
}

pub(super) fn register(
    addr: usize,
    create: impl FnOnce() -> Registered,
    existing: impl FnOnce(*mut WeakControlBlock),
) -> *mut WeakControlBlock {
    let _guard = Shard::acquire();
    let ptr = STATE.block.load(Relaxed);
    if ptr.is_null() {
        let entry = create();
        assert!(!entry.block.is_null());
        STATE.key.store(addr, Relaxed);
        put(&entry);
        entry.block
    } else {
        assert_eq!(
            STATE.key.load(Relaxed),
            addr,
            "registry model needs another key"
        );
        existing(ptr);
        ptr
    }
}

fn put(entry: &Registered) {
    STATE.block.store(entry.block, Relaxed);
    STATE.target.store(entry.target, Relaxed);
    STATE.actor.store(entry.actor, Relaxed);
    STATE.noted.store(entry.noted, Relaxed);
}

fn get() -> Option<Registered> {
    let block = STATE.block.load(Relaxed);
    (!block.is_null()).then(|| Registered {
        block,
        target: STATE.target.load(Relaxed),
        actor: STATE.actor.load(Relaxed),
        noted: STATE.noted.load(Relaxed),
    })
}

pub(super) fn unregister(addr: usize) -> Option<Registered> {
    let _guard = Shard::acquire();
    if STATE.key.load(Relaxed) != addr {
        return None;
    }
    let entry = get();
    STATE.block.store(null_mut(), Relaxed);
    entry
}

pub(super) fn visit(shard: usize, mut visit: impl FnMut(&mut Registered)) -> bool {
    if shard > 0 {
        return false;
    }
    let _guard = Shard::acquire();
    if let Some(mut entry) = get() {
        visit(&mut entry);
        put(&entry);
    }
    true
}

pub(super) fn empty() -> bool {
    STATE.block.load(Relaxed).is_null() && !STATE.locked.load(Relaxed)
}
