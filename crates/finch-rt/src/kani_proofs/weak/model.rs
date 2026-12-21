//! One target can be registered at a time. A second live key is a proof
//! failure, not a collision. An expired block outside the table can still
//! have outstanding slots. No hashing, OS locks or concurrent scheduling
//! are modeled. The callbacks run while this shard is exclusively borrowed.

use core::cell::{RefCell, RefMut};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering::Relaxed};

use crate::arc::weak::WeakControlBlock;

pub(crate) struct StateLock<T>(RefCell<T>);

impl<T> StateLock<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(RefCell::new(value))
    }

    pub(crate) fn lock(&self) -> std::sync::LockResult<RefMut<'_, T>> {
        Ok(self.0.borrow_mut())
    }
}

static KEY: AtomicUsize = AtomicUsize::new(0);
static BLOCK: AtomicPtr<WeakControlBlock> = AtomicPtr::new(null_mut());
static LOCKED: AtomicBool = AtomicBool::new(false);

// Observe the destructor of a real field inside each Box. This catches
// mem::forget even when the live-block metric was decremented. Miri checks
// the native allocator for leaks independently.
static DROPS: AtomicUsize = AtomicUsize::new(0);

impl<T> Drop for StateLock<T> {
    fn drop(&mut self) {
        assert!(
            self.0.try_borrow_mut().is_ok(),
            "drop requires the target lock to be free"
        );
        DROPS.fetch_add(1, Relaxed);
    }
}

pub(super) fn start() {
    KEY.store(0, Relaxed);
    BLOCK.store(null_mut(), Relaxed);
    LOCKED.store(false, Relaxed);
    DROPS.store(0, Relaxed);
}

pub(super) fn drops() -> usize {
    DROPS.load(Relaxed)
}

struct Shard;

impl Shard {
    fn acquire() -> Self {
        assert!(!LOCKED.swap(true, Relaxed), "nested registry operation");
        Self
    }
}

impl Drop for Shard {
    fn drop(&mut self) {
        LOCKED.store(false, Relaxed);
    }
}

pub(super) fn register(
    addr: usize,
    create: impl FnOnce() -> *mut WeakControlBlock,
    existing: impl FnOnce(*mut WeakControlBlock),
) -> *mut WeakControlBlock {
    let _guard = Shard::acquire();
    let ptr = BLOCK.load(Relaxed);
    if ptr.is_null() {
        let allocated = create();
        assert!(!allocated.is_null());
        KEY.store(addr, Relaxed);
        BLOCK.store(allocated, Relaxed);
        allocated
    } else {
        assert_eq!(KEY.load(Relaxed), addr, "registry model needs another key");
        existing(ptr);
        ptr
    }
}

pub(super) fn unregister(addr: usize) -> Option<*mut WeakControlBlock> {
    let _guard = Shard::acquire();
    if KEY.load(Relaxed) != addr {
        return None;
    }
    let ptr = BLOCK.swap(null_mut(), Relaxed);
    (!ptr.is_null()).then_some(ptr)
}

pub(super) fn visit(mut visit: impl FnMut(*mut WeakControlBlock)) {
    let _guard = Shard::acquire();
    let ptr = BLOCK.load(Relaxed);
    if !ptr.is_null() {
        visit(ptr);
    }
}

pub(super) fn empty() -> bool {
    BLOCK.load(Relaxed).is_null() && !LOCKED.load(Relaxed)
}
