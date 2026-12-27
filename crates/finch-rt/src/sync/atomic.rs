//! Sequentially consistent checked `Atomic<Int>` (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`,
//! `guide/src/green-threads.md#structured-parallelism-with-par-let`, historical design archive: `book/plan.md` line 500).
//!
//! All public operations use `Ordering::SeqCst`. `add` returns the **new**
//! `i64` and `fetch_add` returns the **previous** `i64`, checking signed
//! 64-bit overflow via `checked_add` **before** committing so a wrapped value
//! is never stored.

use crate::arc::header::rt_rc_dec_acyclic;
use crate::arc::rt_handle::{HandleDesc, handle_ref, module_handle, new_handle};
use crate::sharded::Padded;
use finch_abi::ObjHeader;
use std::sync::Arc;
use std::sync::atomic::AtomicPtr;
use std::sync::atomic::{AtomicI64, Ordering};

/// Error returned by fallible checked atomic addition when signed `i64`
/// overflow would occur (without modifying the stored value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomicOverflowError {
    pub current: i64,
    pub delta: i64,
}

/// Cache-line-isolated `AtomicI64` kernel shared by both [`AtomicInt`] and
/// single-box C ABI [`RtAtomic`] handles.
#[derive(Debug)]
struct AtomicSlot(Padded<AtomicI64>);

impl AtomicSlot {
    const fn new(initial: i64) -> Self {
        Self(Padded(AtomicI64::new(initial)))
    }

    #[inline]
    fn read(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }

    #[inline]
    fn store(&self, value: i64) {
        self.0.store(value, Ordering::SeqCst);
    }

    #[inline]
    fn try_add(&self, delta: i64) -> Result<i64, AtomicOverflowError> {
        self.checked_add_impl(delta, |_, _| {}, |_, _| {})
            .map(|(_, next)| next)
    }

    #[inline]
    fn try_fetch_add(&self, delta: i64) -> Result<i64, AtomicOverflowError> {
        self.checked_add_impl(delta, |_, _| {}, |_, _| {})
            .map(|(prev, _)| prev)
    }

    fn checked_add_impl<B, A>(
        &self,
        delta: i64,
        mut before_cas: B,
        after_cas: A,
    ) -> Result<(i64, i64), AtomicOverflowError>
    where
        B: FnMut(usize, i64),
        A: FnOnce(i64, i64),
    {
        let mut attempt = 0usize;
        let mut current = self.0.load(Ordering::SeqCst);
        loop {
            let Some(next) = current.checked_add(delta) else {
                return Err(AtomicOverflowError { current, delta });
            };
            before_cas(attempt, current);
            attempt += 1;
            match self
                .0
                .compare_exchange(current, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(prev) => {
                    after_cas(prev, next);
                    return Ok((prev, next));
                }
                Err(observed) => {
                    current = observed;
                }
            }
        }
    }
}

/// Shareable handle to a sequentially consistent checked `Int` (`i64`) counter.
///
/// Cloning the handle produces an alias pointing to the same underlying atomic
/// counter (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).
#[derive(Clone, Debug)]
pub struct AtomicInt {
    inner: Arc<AtomicSlot>,
}

impl AtomicInt {
    /// Creates a fresh counter initialized to `initial`.
    pub fn new(initial: i64) -> Self {
        Self {
            inner: Arc::new(AtomicSlot::new(initial)),
        }
    }

    /// Reads the current value with `Ordering::SeqCst`.
    pub fn read(&self) -> i64 {
        self.inner.read()
    }

    /// Stores `value` with `Ordering::SeqCst`.
    pub fn store(&self, value: i64) {
        self.inner.store(value);
    }

    /// Atomically adds `delta`, checking signed overflow before storing, and
    /// returns the **new** value (`guide/src/stdlib/sync.md#atomicint`).
    ///
    /// Panics on signed `i64` overflow without storing a wrapped value.
    pub fn add(&self, delta: i64) -> i64 {
        match self.inner.try_add(delta) {
            Ok(next) => next,
            Err(err) => crate::trap::trap_atomic_overflow("add", err.current, err.delta),
        }
    }

    /// Atomically adds `delta`, checking signed overflow before storing, and
    /// returns the **previous** value (`guide/src/stdlib/sync.md#atomicint`).
    ///
    /// Panics on signed `i64` overflow without storing a wrapped value.
    pub fn fetch_add(&self, delta: i64) -> i64 {
        match self.inner.try_fetch_add(delta) {
            Ok(prev) => prev,
            Err(err) => crate::trap::trap_atomic_overflow("fetchAdd", err.current, err.delta),
        }
    }

    /// Fallible variant of [`Self::add`] returning `Err(AtomicOverflowError)`
    /// without modifying the stored value if `current + delta` overflows `i64`.
    pub fn try_add(&self, delta: i64) -> Result<i64, AtomicOverflowError> {
        self.inner.try_add(delta)
    }

    /// Fallible variant of [`Self::fetch_add`] returning
    /// `Err(AtomicOverflowError)` without modifying the stored value if
    /// `current + delta` overflows `i64`.
    pub fn try_fetch_add(&self, delta: i64) -> Result<i64, AtomicOverflowError> {
        self.inner.try_fetch_add(delta)
    }

    /// Deterministic test hook for forcing CAS retries and post-CAS pauses
    /// (historical design archive: `book/plan.md` lines 508–512).
    ///
    /// `before_cas(attempt_index, observed_current)` runs right before each
    /// `compare_exchange` attempt; `after_cas(prev, next)` runs immediately
    /// after the winning CAS succeeds and before returning to the caller.
    pub fn add_with_hooks<B, A>(&self, delta: i64, before_cas: B, after_cas: A) -> i64
    where
        B: FnMut(usize, i64),
        A: FnOnce(i64, i64),
    {
        match self.inner.checked_add_impl(delta, before_cas, after_cas) {
            Ok((_, next)) => next,
            Err(err) => crate::trap::trap_atomic_overflow("add", err.current, err.delta),
        }
    }

    /// Deterministic test hook variant of [`Self::fetch_add`].
    pub fn fetch_add_with_hooks<B, A>(&self, delta: i64, before_cas: B, after_cas: A) -> i64
    where
        B: FnMut(usize, i64),
        A: FnOnce(i64, i64),
    {
        match self.inner.checked_add_impl(delta, before_cas, after_cas) {
            Ok((prev, _)) => prev,
            Err(err) => crate::trap::trap_atomic_overflow("fetchAdd", err.current, err.delta),
        }
    }
}

// ---------------------------------------------------------------------------
// C ABI exports matching `finch_abi::symbols`
// ---------------------------------------------------------------------------

/// An owned counter and any compiler-internal borrow pins refer to a
/// single stable object. The last release destroys the payload once.
pub type RtAtomic = ObjHeader;

static ATOMIC_DESC: HandleDesc<AtomicSlot> = HandleDesc::new(0x4649_4E43_485F_4154);

#[unsafe(no_mangle)]
pub extern "C" fn rt_atomic_new(initial: i64) -> *mut RtAtomic {
    new_handle(&ATOMIC_DESC, AtomicSlot::new(initial))
}

/// # Safety
/// The caller holds a live counter for the duration of the returned borrow.
// SAFETY: Callers hold a pin on a counter created by rt_atomic_new.
// KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
#[inline]
unsafe fn counter<'a>(atomic: *const RtAtomic) -> &'a AtomicSlot {
    // SAFETY: The caller holds the allocation alive, including its payload.
    // KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
    match unsafe { handle_ref::<AtomicSlot>(atomic, &ATOMIC_DESC) } {
        Some(counter) => counter,
        None => std::process::abort(),
    }
}

/// Publish the declaration's one permanent claim. Racing initializers
/// discard the losing allocation. Each read returns its own lifetime pin.
///
/// # Safety
/// The slot is a distinct, zero-initialized, pointer-aligned compiler
/// global. It remains allocated and exclusively managed here until exit.
// SAFETY: The compiler emits a single atomic pointer per declaration.
// KANI: proof_module_atomic_identity
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_module_atomic(
    slot: &AtomicPtr<RtAtomic>,
    initial: i64,
) -> *mut RtAtomic {
    // SAFETY: The dedicated slot holds only fresh shared counter handles.
    // KANI: proof_module_atomic_identity
    unsafe { module_handle(slot, || rt_atomic_new(initial)) }
}

/// Reads the current value with `Ordering::SeqCst`
/// (`finch_abi::symbols::RT_ATOMIC_READ`).
///
/// # Safety
/// `atomic` must be a valid non-null pointer returned by `rt_atomic_new`.
// KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_atomic_read(atomic: *const RtAtomic) -> i64 {
    // SAFETY: Caller guarantees `atomic` is a valid live `RtAtomic` pointer.
    // KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
    unsafe { counter(atomic).read() }
}

/// Stores `value` with `Ordering::SeqCst`
/// (`finch_abi::symbols::RT_ATOMIC_STORE`).
///
/// # Safety
/// `atomic` must be a valid non-null pointer returned by `rt_atomic_new`.
// KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_atomic_store(atomic: *mut RtAtomic, value: i64) {
    // SAFETY: Caller guarantees `atomic` is a valid live `RtAtomic` pointer.
    // KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
    unsafe { counter(atomic).store(value) };
}

/// Atomically adds `delta`, aborting on signed `i64` overflow without storing
/// a wrapped value, and returns the **new** value
/// (`finch_abi::symbols::RT_ATOMIC_ADD`).
///
/// # Safety
/// `atomic` must be a valid non-null pointer returned by `rt_atomic_new`.
// KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
#[runtime(names_caller)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_atomic_add(atomic: *mut RtAtomic, delta: i64) -> i64 {
    // SAFETY: Caller guarantees `atomic` is a valid live `RtAtomic` pointer.
    // KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
    match unsafe { counter(atomic).try_add(delta) } {
        Ok(next) => next,
        Err(err) => crate::trap::atomic_overflow("add", err.current, err.delta),
    }
}

/// Atomically adds `delta`, aborting on signed `i64` overflow without storing
/// a wrapped value, and returns the **previous** value
/// (`finch_abi::symbols::RT_ATOMIC_FETCH_ADD`).
///
/// # Safety
/// `atomic` must be a valid non-null pointer returned by `rt_atomic_new`.
// KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
#[runtime(names_caller)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_atomic_fetch_add(atomic: *mut RtAtomic, delta: i64) -> i64 {
    // SAFETY: Caller guarantees `atomic` is a valid live `RtAtomic` pointer.
    // KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
    match unsafe { counter(atomic).try_fetch_add(delta) } {
        Ok(prev) => prev,
        Err(err) => crate::trap::atomic_overflow("fetchAdd", err.current, err.delta),
    }
}

/// Frees a C ABI `RtAtomic` handle allocated by `rt_atomic_new`.
///
/// # Safety
/// `atomic` must be null or a live handle, with one claim transferred to this call.
// KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
pub unsafe fn rt_atomic_free(atomic: *mut RtAtomic) {
    // SAFETY: The caller transfers one live claim or null.
    // KANI: proof_atomic_c_abi_lifecycle_and_checked_overflow
    unsafe { rt_rc_dec_acyclic(atomic) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_try_add_and_null_free_are_panic_free() {
        let max = AtomicInt::new(i64::MAX);
        assert_eq!(
            max.try_add(1),
            Err(AtomicOverflowError {
                current: i64::MAX,
                delta: 1,
            })
        );
        assert_eq!(max.read(), i64::MAX);

        let min = AtomicInt::new(i64::MIN);
        assert_eq!(
            min.try_fetch_add(-1),
            Err(AtomicOverflowError {
                current: i64::MIN,
                delta: -1,
            })
        );
        assert_eq!(min.read(), i64::MIN);

        // SAFETY: Null pointer is explicitly a safe no-op.
        unsafe { rt_atomic_free(std::ptr::null_mut()) };
    }
}
