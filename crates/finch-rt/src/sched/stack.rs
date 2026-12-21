//! Guarded task stack segments allocated via `mmap` with a `PROT_NONE` guard page.
//!
//! Per `guide/src/green-threads.md`:
//! - The default usable reservation is `finch_abi::DEFAULT_TASK_STACK_BYTES`.
//! - On macOS arm64 (Apple Silicon), hardware page size is 16 KiB
//!   (`finch_abi::GUARD_PAGE_BYTES_MACOS_ARM64`), placed as a `PROT_NONE` guard page
//!   at the low end of the downward-growing stack.
//! - Initial stack pointers are strictly 16-byte aligned (`STACK_ALIGNMENT_BYTES`).
//! - A completed task's `GuardedStack` is reclaimed ONLY from the worker's scheduler
//!   stack after switching off the task stack.

use std::io;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::{GUARD_PAGE_BYTES_LINUX, GUARD_PAGE_BYTES_MACOS_ARM64, STACK_ALIGNMENT_BYTES};

/// Default virtual reservation for the first segment of a green thread (64 KiB).
///
/// Anonymous pages get physical backing on demand. Task frames stay at
/// stable addresses, including while parked. Leave headroom for generated
/// Finch calls and native routines that still execute on the task stack.
pub const DEFAULT_RUNTIME_TASK_STACK_BYTES: usize = finch_abi::DEFAULT_TASK_STACK_BYTES;

/// One demand-paged reservation per worker. The old 256 KiB guard
/// boundary is too close even for a three-byte gzip call in a debug
/// runtime on macOS arm64. See `scripts/test-stack-memory.py`.
pub const DEFAULT_NATIVE_CALL_STACK_BYTES: usize = 1024 * 1024;

static LIVE_STACK_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Returns the number of currently live `mmap`-backed guarded stacks.
pub fn live_stack_count() -> usize {
    LIVE_STACK_COUNT.load(Ordering::Acquire)
}

/// Returns the host hardware page size in bytes.
pub fn host_page_size() -> usize {
    // SAFETY: `sysconf(_SC_PAGESIZE)` is thread-safe and has no preconditions.
    // KANI: proof_guarded_stack_layout_and_alignment
    let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if raw > 0 {
        raw as usize
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        GUARD_PAGE_BYTES_MACOS_ARM64
    } else {
        GUARD_PAGE_BYTES_LINUX
    }
}

/// Checked round-up of `size` to a multiple of `page_size` (which must be a non-zero power of two).
pub(crate) const fn checked_align_up(size: usize, page_size: usize) -> Option<usize> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return None;
    }
    let mask = page_size - 1;
    match size.checked_add(mask) {
        Some(sum) => Some(sum & !mask),
        None => None,
    }
}

/// Computes overflow-checked `(guard_size, usable_size, total_size)` for a `GuardedStack`.
pub(crate) fn compute_guarded_stack_layout(
    requested_usable_bytes: usize,
    page_size: usize,
    min_guard: usize,
) -> Option<(usize, usize, usize)> {
    if page_size == 0 || !page_size.is_power_of_two() || min_guard == 0 {
        return None;
    }
    let guard_size = checked_align_up(min_guard, page_size)?;
    let usable_req = if requested_usable_bytes < page_size {
        page_size
    } else {
        requested_usable_bytes
    };
    let usable_size = checked_align_up(usable_req, page_size)?;
    let total_size = guard_size.checked_add(usable_size)?;
    Some((guard_size, usable_size, total_size))
}

/// Computes `(stack_lo, stack_hi, initial_sp)` from a valid base pointer and checked sizes.
///
/// # Safety
/// `base` must point to a valid allocation of at least `total_size` bytes where
/// `guard_size < total_size` and `total_size - guard_size >= STACK_ALIGNMENT_BYTES`.
// KANI: proof_guarded_stack_bounds_and_initial_sp
pub(crate) unsafe fn stack_bounds_from_base(
    base: NonNull<u8>,
    guard_size: usize,
    total_size: usize,
) -> (*mut u8, *mut u8, *mut u8) {
    // SAFETY: Caller guarantees `guard_size < total_size <= allocation_size`.
    // KANI: proof_guarded_stack_bounds_and_initial_sp
    let stack_lo = unsafe { base.as_ptr().add(guard_size) };
    // SAFETY: Caller guarantees `total_size <= allocation_size`.
    // KANI: proof_guarded_stack_bounds_and_initial_sp
    let stack_hi = unsafe { base.as_ptr().add(total_size) };
    let align_mask = !(STACK_ALIGNMENT_BYTES - 1);
    let initial_sp = stack_hi.map_addr(|addr| addr & align_mask);
    (stack_lo, stack_hi, initial_sp)
}

/// A fixed-size downward-growing stack segment with an inaccessible `PROT_NONE` guard page at base.
///
/// Layout in virtual memory (low address to high address):
/// ```text
/// [ base .. base + guard_size )            -> PROT_NONE guard page(s)
/// [ stack_lo .. stack_hi )                 -> PROT_READ | PROT_WRITE usable stack
/// ```
#[derive(Debug)]
pub struct GuardedStack {
    base: NonNull<u8>,
    guard_size: usize,
    usable_size: usize,
    total_size: usize,
}

// SAFETY: A `GuardedStack` is an owned anonymous `mmap` region not bound to any
// OS thread; transferring ownership to a scheduler worker for execution or
// reclamation is sound as long as only one thread executes on it at a time.
// KANI: proof_guarded_stack_layout_and_alignment
unsafe impl Send for GuardedStack {}

impl GuardedStack {
    /// Allocates a guarded stack with the default usable virtual size (64 KiB,
    /// demand-paged) and one hardware guard page (16 KiB on macOS arm64).
    pub fn allocate_default() -> io::Result<Self> {
        Self::allocate(DEFAULT_RUNTIME_TASK_STACK_BYTES)
    }

    /// Allocates one guarded stack per worker for synchronous native calls.
    pub fn allocate_native_call_stack() -> io::Result<Self> {
        Self::allocate(DEFAULT_NATIVE_CALL_STACK_BYTES)
    }

    /// Allocates a guarded stack with at least `requested_usable_bytes` of writable stack
    /// memory plus a `PROT_NONE` guard region at the base.
    pub fn allocate(requested_usable_bytes: usize) -> io::Result<Self> {
        let page_size = host_page_size();
        assert!(
            page_size.is_power_of_two(),
            "host page size must be a power of two"
        );

        let min_guard = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            page_size.max(GUARD_PAGE_BYTES_MACOS_ARM64)
        } else {
            page_size.max(GUARD_PAGE_BYTES_LINUX)
        };
        let (guard_size, usable_size, total_size) =
            compute_guarded_stack_layout(requested_usable_bytes, page_size, min_guard).ok_or_else(
                || io::Error::new(io::ErrorKind::InvalidInput, "stack size overflow"),
            )?;

        let flags = libc::MAP_PRIVATE | libc::MAP_ANON;
        // Mark stack reservations as such on Linux. The allocator can map
        // the exact same number of bytes for unrelated data. The guard
        // remains an explicit mprotect on every platform.
        #[cfg(target_os = "linux")]
        let flags = flags | libc::MAP_STACK;

        // SAFETY: Anonymous private mapping of `total_size > 0` bytes with `fd = -1` and
        // `offset = 0` is safe; we check for `MAP_FAILED` before using the pointer.
        // KANI: proof_guarded_stack_layout_and_alignment
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                total_size,
                libc::PROT_READ | libc::PROT_WRITE,
                flags,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `raw` points to a fresh page-aligned mapping of `total_size` bytes where
        // `guard_size` is page-aligned and `guard_size < total_size`.
        // KANI: proof_guarded_stack_layout_and_alignment
        let protect_res = unsafe { libc::mprotect(raw, guard_size, libc::PROT_NONE) };
        if protect_res != 0 {
            let err = io::Error::last_os_error();
            // SAFETY: Roll back the mapping we just created on `mprotect` failure.
            // KANI: proof_guarded_stack_layout_and_alignment
            unsafe {
                let _ = libc::munmap(raw, total_size);
            }
            return Err(err);
        }

        let base = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null without MAP_FAILED"))?;

        LIVE_STACK_COUNT.fetch_add(1, Ordering::AcqRel);

        Ok(Self {
            base,
            guard_size,
            usable_size,
            total_size,
        })
    }

    /// Low address of the inaccessible guard page region.
    pub fn guard_lo(&self) -> *const u8 {
        self.base.as_ptr()
    }

    /// Size of the `PROT_NONE` guard region in bytes (16 KiB on macOS arm64).
    pub fn guard_size(&self) -> usize {
        self.guard_size
    }

    /// Lowest writable address of the usable stack region (`base + guard_size`).
    pub fn stack_lo(&self) -> *mut u8 {
        // SAFETY: `guard_size < total_size`, so `base + guard_size` stays within the allocation.
        // KANI: proof_guarded_stack_bounds_and_initial_sp
        unsafe { stack_bounds_from_base(self.base, self.guard_size, self.total_size).0 }
    }

    /// Highest address (exclusive) of the usable stack region (`base + total_size`).
    pub fn stack_hi(&self) -> *mut u8 {
        // SAFETY: `total_size` is the exact byte length of the `mmap` allocation.
        // KANI: proof_guarded_stack_bounds_and_initial_sp
        unsafe { stack_bounds_from_base(self.base, self.guard_size, self.total_size).1 }
    }

    /// Usable writable stack size in bytes.
    pub fn usable_size(&self) -> usize {
        self.usable_size
    }

    /// Total mapped virtual size in bytes (`guard_size + usable_size`).
    pub fn total_size(&self) -> usize {
        self.total_size
    }

    /// Returns the strictly 16-byte aligned initial stack pointer at the top of the stack.
    pub fn initial_sp(&self) -> *mut u8 {
        // SAFETY: `self.base` covers `self.total_size` bytes with `guard_size < total_size`.
        // KANI: proof_guarded_stack_bounds_and_initial_sp
        unsafe { stack_bounds_from_base(self.base, self.guard_size, self.total_size).2 }
    }

    /// Returns `true` if `addr` lies within the usable stack bounds `[stack_lo, stack_hi]`.
    pub fn contains_sp(&self, sp: usize) -> bool {
        let lo = self.stack_lo().addr();
        let hi = self.stack_hi().addr();
        sp >= lo && sp <= hi
    }
}

impl Drop for GuardedStack {
    fn drop(&mut self) {
        // SAFETY: `self.base` and `self.total_size` came from a successful `libc::mmap`
        // call in `GuardedStack::allocate`. The scheduler guarantees a task's stack is
        // only dropped from the worker's scheduler stack after switching off it.
        // KANI: proof_guarded_stack_layout_and_alignment
        let rc =
            unsafe { libc::munmap(self.base.as_ptr().cast::<libc::c_void>(), self.total_size) };
        debug_assert_eq!(rc, 0, "munmap of guarded stack failed");
        LIVE_STACK_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use finch_abi::DEFAULT_TASK_STACK_BYTES;

    #[test]
    fn allocates_guarded_stack_with_alignment_and_reclaims() {
        let stack = GuardedStack::allocate_default().expect("mmap stack");
        assert!(live_stack_count() >= 1);
        assert_eq!(stack.usable_size(), DEFAULT_TASK_STACK_BYTES);
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(stack.guard_size(), GUARD_PAGE_BYTES_MACOS_ARM64);
        }
        if cfg!(target_os = "linux") {
            let expected_guard = host_page_size().max(GUARD_PAGE_BYTES_LINUX);
            assert_eq!(stack.guard_size(), expected_guard);
            assert_eq!(stack.guard_size() % host_page_size(), 0);
        }
        let sp = stack.initial_sp();
        assert_eq!(sp.addr() % STACK_ALIGNMENT_BYTES, 0);
        assert!(stack.contains_sp(sp.addr()));
        assert!(stack.contains_sp(stack.stack_lo().addr()));
        assert!(!stack.contains_sp(stack.guard_lo().addr()));

        // Touch lowest and highest usable bytes to confirm read/write protection.
        // SAFETY: `stack_lo` and `stack_hi - 1` are inside the writable `PROT_READ|PROT_WRITE` region.
        unsafe {
            std::ptr::write_volatile(stack.stack_lo(), 0xA5);
            assert_eq!(std::ptr::read_volatile(stack.stack_lo()), 0xA5);
            let top_byte = stack.stack_hi().sub(1);
            std::ptr::write_volatile(top_byte, 0x5A);
            assert_eq!(std::ptr::read_volatile(top_byte), 0x5A);
        }
        drop(stack);
    }
}
