//! Scope shared and exclusive borrows in single-threaded Kani traces.
//! Native and Miri builds use the production locks. This model has no
//! scheduling, wakeups or poison recovery.
use core::cell::{Ref, RefCell, RefMut};
use core::marker::PhantomData;
use std::sync::LockResult;

pub(crate) struct Mutex<T>(RefCell<T>);

// SAFETY: Only sequential Kani harnesses compile this module. They never
// share this cell with another thread or a native callback. The bound
// preserves the payload requirement of std::sync::Mutex. A concurrent
// proof must use a synchronization primitive instead.
unsafe impl<T: Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(RefCell::new(value))
    }

    pub(crate) fn lock(&self) -> LockResult<RefMut<'_, T>> {
        let Ok(guard) = self.0.try_borrow_mut() else {
            panic!("exclusive borrow overlaps an active guard")
        };
        Ok(guard)
    }
}

// A shared read exposes &T. Keep the additional T: Sync requirement of
// std::sync::RwLock even though the model only runs one thread.
pub(crate) struct RwLock<T> {
    state: Mutex<T>,
    shared: PhantomData<T>,
}

impl<T> RwLock<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            state: Mutex::new(value),
            shared: PhantomData,
        }
    }

    pub(crate) fn read(&self) -> LockResult<Ref<'_, T>> {
        let Ok(guard) = self.state.0.try_borrow() else {
            panic!("read overlaps an exclusive guard")
        };
        Ok(guard)
    }

    pub(crate) fn write(&self) -> LockResult<RefMut<'_, T>> {
        self.state.lock()
    }
}
