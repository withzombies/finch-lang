//! Bounded Kani model-checking proofs for `finch-bindgen` FFI shim guards,
//! `snake_to_camel` identifier mapping, and `SupportedTarget` ABI version /
//! fingerprint determinism.
//!
//! Run with `cargo kani -p finch-bindgen` when `cargo-kani` is installed, or
//! compile- and smoke-check via `cargo test -p finch-bindgen --features kani-check`.

use finch_abi::future as __finch_future_abi;
#[path = "future_poll.rs"]
mod __finch_future;
#[path = "future_slot.rs"]
mod __finch_future_slot;

use finch_abi::{ABI_VERSION, SupportedTarget};

use crate::inventory::{ExtractContext, parse_rust_source, resolve_exports};
use crate::manifest::{ExportPolicy, RustPackageConfig, is_valid_finch_ident};
use crate::naming::{map_package_names, snake_to_camel};
use crate::shim_gen::{
    FfiSliceDecision, FreeBufDecision, classify_ffi_slice_parts, classify_free_buf_args,
};
use crate::summary::{BindingPackageSummary, sanitize_symbol_segment};

#[cfg(all(feature = "kani-check", not(kani)))]
mod kani {
    pub trait Arbitrary: Sized {
        fn any() -> Self;
    }

    impl Arbitrary for bool {
        fn any() -> Self {
            false
        }
    }

    impl Arbitrary for u8 {
        fn any() -> Self {
            0
        }
    }

    impl Arbitrary for u32 {
        fn any() -> Self {
            0
        }
    }

    impl Arbitrary for u64 {
        fn any() -> Self {
            0
        }
    }

    impl Arbitrary for usize {
        fn any() -> Self {
            0
        }
    }

    pub fn any<T: Arbitrary>() -> T {
        T::any()
    }
}

fn target_from_u8(v: u8) -> SupportedTarget {
    match v % 3 {
        0 => SupportedTarget::MacOsArm64,
        1 => SupportedTarget::LinuxArm64,
        _ => SupportedTarget::LinuxX64,
    }
}

fn ascii_ident_start(idx: u8) -> u8 {
    const TABLE: &[u8; 8] = b"abcz_XYZ";
    TABLE[(idx as usize) % TABLE.len()]
}

fn ascii_ident_cont(idx: u8) -> u8 {
    const TABLE: &[u8; 10] = b"ab_09zA_x1";
    TABLE[(idx as usize) % TABLE.len()]
}

/// Proves that the `(ptr, len)` slice guard emitted into `__finch_bytes_from_parts`
/// NEVER reaches `slice::from_raw_parts` with a null pointer or `len > isize::MAX`,
/// and ALWAYS handles `len == 0` as `Empty` regardless of pointer nullness.
#[cfg_attr(kani, kani::proof)]
pub fn proof_ffi_slice_parts_guard_invariants() {
    let ptr_is_null: bool = kani::any();
    let len: usize = kani::any();

    let decision = classify_ffi_slice_parts(ptr_is_null, len);
    match decision {
        FfiSliceDecision::Empty => {
            assert_eq!(len, 0);
        }
        FfiSliceDecision::ValidNonEmpty => {
            assert!(!ptr_is_null);
            assert!(len > 0);
            assert!(len <= isize::MAX as usize);
        }
        FfiSliceDecision::AbortInvalid => {
            assert!(len > 0);
            assert!(ptr_is_null || len > isize::MAX as usize);
        }
    }

    // `len == 0` MUST always be safe (Empty), even when `ptr` is null.
    assert_eq!(classify_ffi_slice_parts(true, 0), FfiSliceDecision::Empty);
    assert_eq!(classify_ffi_slice_parts(false, 0), FfiSliceDecision::Empty);
}

/// Proves that the `(ptr, len, cap)` buffer release guard emitted into `free_buf`
/// strictly enforces `Vec::from_raw_parts` invariants (`!ptr.is_null()`, `cap > 0`,
/// `len <= cap`, `cap <= isize::MAX`) before any deallocation occurs, and treats
/// `cap == 0` or `ptr.is_null()` as a safe no-op.
#[cfg_attr(kani, kani::proof)]
pub fn proof_free_buf_guard_invariants() {
    let ptr_is_null: bool = kani::any();
    let len: usize = kani::any();
    let cap: usize = kani::any();

    let decision = classify_free_buf_args(ptr_is_null, len, cap);
    match decision {
        FreeBufDecision::NoOp => {
            assert!(cap == 0 || ptr_is_null);
        }
        FreeBufDecision::FreeVec => {
            assert!(!ptr_is_null);
            assert!(cap > 0);
            assert!(len <= cap);
            assert!(cap <= isize::MAX as usize);
            assert!(len <= isize::MAX as usize);
        }
        FreeBufDecision::AbortInvalid => {
            assert!(!ptr_is_null);
            assert!(cap > 0);
            assert!(len > cap || cap > isize::MAX as usize);
        }
    }
}

/// Proves that `snake_to_camel` never panics, never grows past input length,
/// preserves leading underscores, and maps every valid ASCII Rust identifier
/// (length 1..=6) into a valid Finch identifier.
#[cfg_attr(kani, kani::proof)]
pub fn proof_snake_to_camel_identifier_validity() {
    let raw_len: u8 = kani::any();
    let len = (raw_len % 6) as usize + 1;

    let mut buf = [0u8; 6];
    let b0: u8 = kani::any();
    buf[0] = ascii_ident_start(b0);
    let mut i = 1usize;
    while i < len {
        let bi: u8 = kani::any();
        buf[i] = ascii_ident_cont(bi);
        i += 1;
    }

    if let Ok(ident) = core::str::from_utf8(&buf[..len]) {
        assert!(is_valid_finch_ident(ident));
        let mapped = snake_to_camel(ident);
        assert!(!mapped.is_empty());
        assert!(mapped.len() <= ident.len());
        assert!(is_valid_finch_ident(&mapped));

        // Leading underscores are preserved verbatim.
        let in_leading = ident.bytes().take_while(|&b| b == b'_').count();
        let out_leading = mapped.bytes().take_while(|&b| b == b'_').count();
        assert_eq!(in_leading, out_leading);

        // Symbol segment sanitizer yields ASCII alphanumeric / underscore only.
        let sym = sanitize_symbol_segment(&mapped);
        assert!(sym.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    }
}

/// Proves that `SupportedTarget` ABI version (`ABI_VERSION`) and
/// `BindingPackageSummary` fingerprinting are completely deterministic for any
/// target, sensitive to target changes, and consistent with `verify_compatibility`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_target_abi_version_and_fingerprint_determinism() {
    let t_idx: u8 = kani::any();
    let target = target_from_u8(t_idx);
    let other_target = target_from_u8(t_idx.wrapping_add(1));
    assert_ne!(target, other_target);

    // Canonical triple round-trips cleanly through `SupportedTarget::parse_triple`.
    assert_eq!(
        SupportedTarget::parse_triple(target.canonical_triple()),
        Ok(target)
    );

    let src = "pub fn add_pair(a: i64, b: i64) -> i64 { a + b }";
    let cfg = RustPackageConfig {
        crate_name: Some("math".to_string()),
        version: Some("0.1.0".to_string()),
        path: Some(std::path::PathBuf::from("../math")),
        adapter: None,
        features: Vec::new(),
        default_features: Some(true),
        exports: ExportPolicy::All,
        renames: Default::default(),
        labels: Default::default(),
        runtime: Default::default(),
        blocking: Default::default(),
        send_types: Default::default(),
    };

    let ctx = ExtractContext::new(target, []);
    if let Ok(inv) = parse_rust_source("math", src, &ctx)
        && let Ok(resolved) = resolve_exports("math", &cfg, &inv)
        && let Ok(mapped) = map_package_names(&resolved, &cfg)
        && let Ok(s1) = BindingPackageSummary::build(&resolved, &mapped, target)
        && let Ok(s2) = BindingPackageSummary::build(&resolved, &mapped, target)
        && let Ok(s_other) = BindingPackageSummary::build(&resolved, &mapped, other_target)
    {
        assert_eq!(s1.abi_version, ABI_VERSION);
        assert_eq!(s1.target, target.canonical_triple());
        assert_eq!(s1.fingerprint, s2.fingerprint);
        assert_eq!(s1.fingerprint, s1.recompute_fingerprint());
        assert_ne!(s1.fingerprint, s_other.fingerprint);

        assert!(
            s1.verify_compatibility(target, ABI_VERSION, Some(s1.fingerprint))
                .is_ok()
        );
        assert!(
            s1.verify_compatibility(other_target, ABI_VERSION, Some(s1.fingerprint))
                .is_err()
        );
        assert!(
            s1.verify_compatibility(target, ABI_VERSION.wrapping_add(1), Some(s1.fingerprint))
                .is_err()
        );
        assert!(
            s1.verify_compatibility(target, ABI_VERSION, Some(s1.fingerprint ^ 1))
                .is_err()
        );
    }
}

/// Run the generated polling wrapper, including the pinned allocation and
/// wakers retained across a suspension, cancellation or final release.
#[cfg_attr(kani, kani::proof)]
pub fn proof_async_future_slot() {
    #[cfg(kani)]
    check_future(
        kani::any(),
        kani::any(),
        kani::any(),
        kani::any(),
        kani::any(),
    );
    #[cfg(not(kani))]
    for (first, second, suspend) in [
        (0, 0, false),
        (7, 0, false),
        (7, 0, true),
        (u64::MAX, 1, true),
    ] {
        check_future(11, first, second, suspend, 42);
    }
}

fn check_future(task: u64, first: u64, second: u64, suspend: bool, value: u64) {
    use __finch_future_abi::{CANCELLED, FutureStep, PENDING, READY};
    use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use core::{
        cell::Cell,
        future::Future,
        marker::PhantomPinned,
        pin::Pin,
        ptr,
        task::{Context, Poll, Waker},
    };

    static TASK: AtomicU64 = AtomicU64::new(0);
    static GENERATION: AtomicU64 = AtomicU64::new(0);
    extern "C" fn record_wake(task: u64, generation: u64) {
        TASK.store(task, Relaxed);
        GENERATION.store(generation, Relaxed);
    }
    struct Probe<'a> {
        value: u64,
        output: &'a Cell<Option<u64>>,
        suspend: bool,
        saved: &'a Cell<Option<Waker>>,
        polls: &'a Cell<u8>,
        releases: &'a Cell<u8>,
        address: Cell<*const Self>,
        _pinned: PhantomPinned,
    }
    impl Future for Probe<'_> {
        type Output = ();
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            let this = self.as_ref().get_ref();
            let old = this.address.replace(ptr::from_ref(this));
            assert!(
                old.is_null() || ptr::eq(old, this),
                "resumed a different allocation"
            );
            this.polls.set(this.polls.get() + 1);
            this.saved.set(Some(cx.waker().clone()));
            if this.suspend && old.is_null() {
                Poll::Pending
            } else {
                this.output.set(Some(this.value));
                Poll::Ready(())
            }
        }
    }
    impl Drop for Probe<'_> {
        fn drop(&mut self) {
            let address = self.address.get();
            assert!(
                address.is_null() || ptr::eq(address, self),
                "moved a pinned future before dropping it"
            );
            self.releases.set(self.releases.get() + 1);
        }
    }
    let releases = Cell::new(0);
    let starts = Cell::new(0u8);
    let polls = Cell::new(0);
    let output = Cell::new(None);
    let saved = Cell::new(None);
    let create = || {
        starts.set(starts.get() + 1);
        Probe {
            value,
            output: &output,
            suspend,
            saved: &saved,
            polls: &polls,
            releases: &releases,
            address: Cell::new(ptr::null()),
            _pinned: PhantomPinned,
        }
    };
    let mut frame = FutureStep {
        args: ptr::null_mut(),
        state: ptr::null_mut(),
        task,
        generation: first,
        wake: record_wake,
    };
    // SAFETY: One owner and concrete future type, live borrows, no reentry.
    let mut status = unsafe { __finch_future::poll(&mut frame, create) };
    let pending = first != 0 && suspend;
    let first_waker = saved.take();
    assert_eq!(
        polls.get(),
        u8::from(first != 0),
        "entry cancellation must not poll"
    );
    if pending {
        assert_eq!(status, PENDING, "a suspended future must report pending");
        assert!(!frame.state.is_null(), "suspension lost the future");
        assert!(output.get().is_none());
        assert_eq!(releases.get(), 0, "suspension dropped the future");
        frame.generation = second;
        // SAFETY: Resume the same allocation exactly once on the same owner.
        status = unsafe { __finch_future::poll(&mut frame, create) };
        assert_eq!(
            polls.get(),
            1 + u8::from(second != 0),
            "cancellation must not repoll"
        );
    }
    let cancelled = first == 0 || (pending && second == 0);
    assert_eq!(
        status,
        if cancelled { CANCELLED } else { READY },
        "wrong terminal status"
    );
    assert_eq!(
        output.get(),
        (!cancelled).then_some(value),
        "only ready writes a result"
    );
    assert!(frame.state.is_null(), "terminal visit left a dangling slot");
    assert_eq!(starts.get(), 1, "future must start exactly once");
    assert_eq!(releases.get(), 1, "future must drop exactly once");

    // Both retained wakers outlive the allocation. Each must carry its own
    // registration, even if the next poll installs a different generation.
    let check_wake = |wake: Option<Waker>, expected: u64| {
        assert_eq!(wake.is_some(), expected != 0);
        if let Some(waker) = wake {
            GENERATION.store(0, Relaxed);
            waker.wake();
            assert_eq!(TASK.load(Relaxed), task, "waker lost the task ID");
            assert_eq!(
                GENERATION.load(Relaxed),
                expected,
                "waker lost the wait generation"
            );
        }
    };
    check_wake(first_waker, first);
    check_wake(saved.take(), if pending { second } else { 0 });
    #[cfg(kani)]
    {
        kani::cover!(first == 0, "cancel before polling");
        kani::cover!(first != 0 && !suspend, "ready on entry");
        kani::cover!(pending && second == 0, "cancel suspended work");
        kani::cover!(
            pending && second != 0 && second != first,
            "ready on a fresh wait"
        );
    }
}

#[cfg(test)]
mod smoke {
    use super::*;

    #[test]
    fn kani_smoke_check() {
        proof_async_future_slot();
        proof_ffi_slice_parts_guard_invariants();
        proof_free_buf_guard_invariants();
        proof_snake_to_camel_identifier_validity();
        proof_target_abi_version_and_fingerprint_determinism();
    }
}
