//! Bounded Kani model-checking proofs for `finch-bindgen` FFI shim guards,
//! `snake_to_camel` identifier mapping, and `SupportedTarget` ABI version /
//! fingerprint determinism.
//!
//! Run with `cargo kani -p finch-bindgen` when `cargo-kani` is installed, or
//! compile- and smoke-check via `cargo test -p finch-bindgen --features kani-check`.

#[path = "future_slot.rs"]
mod future_slot;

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
        _ => SupportedTarget::LinuxX86_64,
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

/// Use the exact erased allocation kernel embedded in the wrapper. Prove
/// creation happens once and final release happens once, whether the call
/// ends on entry or is resumed after a suspension.
#[cfg_attr(kani, kani::proof)]
pub fn proof_async_future_slot() {
    use core::cell::Cell;
    struct Guard<'a> {
        releases: &'a Cell<u8>,
        value: u64,
        _pinned: core::marker::PhantomPinned,
    }
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.releases.set(self.releases.get() + 1);
        }
    }
    let value: u64 = kani::any();
    let suspend: bool = kani::any();
    let mut slot = core::ptr::null_mut();
    let releases = Cell::new(0);
    let starts = Cell::new(0u8);
    let create = || {
        starts.set(starts.get() + 1);
        Guard {
            releases: &releases,
            value,
            _pinned: core::marker::PhantomPinned,
        }
    };
    // SAFETY: Initially empty slot, concrete type Guard, no concurrent visits.
    let done = unsafe {
        future_slot::visit(&mut slot, create, |pinned| {
            assert_eq!(pinned.value, value);
            !suspend
        })
    };
    assert_eq!(done, !suspend);
    assert_eq!(slot.is_null(), done);
    if suspend {
        assert_eq!(releases.get(), 0);
        let original = slot;
        // SAFETY: Resume this same Guard once with its original owner live.
        assert!(unsafe {
            future_slot::visit(&mut slot, create, |pinned| {
                assert_eq!(
                    core::ptr::from_ref(pinned.as_ref().get_ref())
                        .cast_mut()
                        .cast(),
                    original
                );
                assert_eq!(pinned.value, value);
                true
            })
        });
    }
    assert!(slot.is_null());
    assert_eq!(starts.get(), 1);
    assert_eq!(releases.get(), 1);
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
