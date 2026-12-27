//! Miri runs the same pointer kernels embedded in generated crates. The
//! surrounding test wrappers add counters to observe ownership and drops.
//!
//! Run under both Stacked Borrows and Tree Borrows with strict provenance and
//! symbolic alignment checking:
//! ```sh
//! MIRIFLAGS="-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check" \
//!   cargo +nightly miri test --ignore-rust-version -p finch-bindgen --test miri_ffi_shims
//! MIRIFLAGS="-Zmiri-tree-borrows -Zmiri-strict-provenance -Zmiri-symbolic-alignment-check" \
//!   cargo +nightly miri test --ignore-rust-version -p finch-bindgen --test miri_ffi_shims
//! ```

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    non_snake_case
)]
#![deny(unsafe_op_in_unsafe_fn)]

use core::mem::MaybeUninit;
use core::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::{OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, TypeDesc, TypeFlags};

// ============================================================================
// Simulated target Rust crate items
// ============================================================================

#[derive(Debug)]
struct Widget {
    label: String,
    count: i64,
    drops: Arc<AtomicUsize>,
}

impl Drop for Widget {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug)]
struct WidgetError {
    code: i32,
    drops: Arc<AtomicUsize>,
}

impl Drop for WidgetError {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug)]
struct ZeroSizedToken;

impl Widget {
    fn new(
        label: &str,
        count: i64,
        widget_drops: Arc<AtomicUsize>,
        err_drops: Arc<AtomicUsize>,
    ) -> Result<Self, WidgetError> {
        if label.is_empty() {
            Err(WidgetError {
                code: -1,
                drops: err_drops,
            })
        } else {
            Ok(Self {
                label: label.to_owned(),
                count,
                drops: widget_drops,
            })
        }
    }

    fn read_count(&self) -> i64 {
        self.count
    }

    fn matches_bytes(&self, bytes: &[u8]) -> bool {
        self.label.as_bytes() == bytes
    }

    fn rename_and_bump(&mut self, next_label: &str, delta: i64) -> String {
        self.label = next_label.to_owned();
        self.count += delta;
        format!("{}:{}", self.label, self.count)
    }

    fn into_inner_label(self) -> String {
        self.label.clone()
    }
}

// ============================================================================
// Shared pointer operations, with instrumented entry points below.
// ============================================================================
use finch_abi::shim_buf as __finch_buffer_abi;
use finch_abi::shim_buf::FinchOwnedBuf;
use finch_bindgen::shim_gen as __finch_free_guard;
use finch_bindgen::shim_gen as __finch_slice_guard;
#[path = "../src/shim_gen/handles.rs"]
mod handles;
#[path = "../src/shim_gen/output.rs"]
mod output;
#[path = "../src/shim_gen/owned_buf.rs"]
mod owned_buf;
#[path = "../src/shim_gen/spans.rs"]
mod spans;
use owned_buf::transfer as __finch_into_owned_buf;
use spans::{bytes as __finch_bytes_from_parts, text as __finch_str_from_parts};

/// # Safety
/// This is the sole handback of an unchanged transfer record.
unsafe extern "C" fn __finch_rust_miri_free_buf(ptr: *mut u8, len: usize, cap: usize) {
    // SAFETY: The caller relinquishes the original allocation.
    drop(unsafe { owned_buf::reclaim(ptr, len, cap) });
}

/// # Safety
/// The caller supplies null or the original, unconsumed Widget.
unsafe extern "C" fn __finch_rust_miri_Widget_drop(ptr: *mut u8) {
    // SAFETY: This is the final release of the live handle.
    unsafe { handles::release::<Widget>(ptr) };
}

extern "C" fn __finch_rust_miri_Widget_drop_hook(payload: *mut u8) {
    // SAFETY: ARC supplies a live handle slot or a null payload.
    let raw = unsafe { handles::payload(payload) };
    // SAFETY: This hook is called once on final release.
    unsafe { __finch_rust_miri_Widget_drop(raw) };
}

const fn __finch_rust_miri_Widget_type_desc() -> TypeDesc {
    TypeDesc {
        type_id: 0x4D49_5249_0000_0001,
        size: OBJ_HEADER_SIZE + core::mem::size_of::<*mut u8>(),
        align: OBJ_HEADER_ALIGN,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::IS_CLASS
            .union(TypeFlags::HAS_DROP)
            .union(TypeFlags::SHAREABLE),
        drop_hook: Some(__finch_rust_miri_Widget_drop_hook),
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    }
}

/// # Safety
/// `ptr` must be null or a pointer returned by `Box::into_raw(Box::new(WidgetError))`, freed once.
unsafe extern "C" fn __finch_rust_miri_WidgetError_drop(ptr: *mut u8) {
    // SAFETY: This is the final release of the live handle.
    unsafe { handles::release::<WidgetError>(ptr) };
}

/// # Safety
/// `ptr` must be null or a pointer returned by `Box::into_raw(Box::new(ZeroSizedToken))`, freed once.
unsafe extern "C" fn __finch_rust_miri_ZeroSizedToken_drop(ptr: *mut u8) {
    // SAFETY: This is the final release of the live handle.
    unsafe { handles::release::<ZeroSizedToken>(ptr) };
}

/// # Safety
/// Caller upholds span and out-pointer contracts matching `shim_gen.rs`.
unsafe extern "C" fn __finch_rust_miri_Widget_new(
    arg_0_ptr: *const u8,
    arg_0_len: usize,
    arg_1: i64,
    widget_drops_ptr: *const AtomicUsize,
    err_drops_ptr: *const AtomicUsize,
    out_ok: *mut *mut u8,
    out_err: *mut *mut u8,
) -> u8 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `(arg_0_ptr, arg_0_len)` is valid for this call.
        let arg_0 = unsafe { __finch_str_from_parts(arg_0_ptr, arg_0_len) };
        // SAFETY: Test harness passes valid `Arc::into_raw` pointers (reclaimed once here).
        let widget_drops = unsafe { Arc::from_raw(widget_drops_ptr) };
        // SAFETY: Test harness passes valid `Arc::into_raw` pointers (reclaimed once here).
        let err_drops = unsafe { Arc::from_raw(err_drops_ptr) };
        let res = Widget::new(arg_0, arg_1, widget_drops, err_drops);
        match res {
            Ok(v) => {
                // SAFETY: `out_ok` is live, aligned and writable.
                unsafe { output::write(out_ok, Box::into_raw(Box::new(v)).cast::<u8>()) };
                0u8
            }
            Err(e) => {
                // SAFETY: `out_err` is live, aligned and writable.
                unsafe { output::write(out_err, Box::into_raw(Box::new(e)).cast::<u8>()) };
                1u8
            }
        }
    })) {
        Ok(val) => val,
        Err(_) => std::process::abort(),
    }
}

/// # Safety
/// Caller guarantees `self_ptr` points to a valid live `Widget`.
unsafe extern "C" fn __finch_rust_miri_Widget_read_count(self_ptr: *const u8) -> i64 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees live `Widget`.
        let this = unsafe { handles::shared::<Widget>(self_ptr) };
        this.read_count()
    })) {
        Ok(val) => val,
        Err(_) => std::process::abort(),
    }
}

/// # Safety
/// Caller guarantees `self_ptr` points to a valid live `Widget` and `(arg_0_ptr, arg_0_len)` is valid.
unsafe extern "C" fn __finch_rust_miri_Widget_matches_bytes(
    self_ptr: *const u8,
    arg_0_ptr: *const u8,
    arg_0_len: usize,
) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees live `Widget`.
        let this = unsafe { handles::shared::<Widget>(self_ptr) };
        // SAFETY: Caller guarantees `(arg_0_ptr, arg_0_len)` is valid for this call.
        let arg_0 = unsafe { __finch_bytes_from_parts(arg_0_ptr, arg_0_len) };
        this.matches_bytes(arg_0)
    })) {
        Ok(val) => val,
        Err(_) => std::process::abort(),
    }
}

/// # Safety
/// Caller guarantees exclusive mutable access to `self_ptr` and valid span/out-pointer.
unsafe extern "C" fn __finch_rust_miri_Widget_rename_and_bump(
    self_ptr: *mut u8,
    arg_0_ptr: *const u8,
    arg_0_len: usize,
    arg_1: i64,
    out_ret: *mut FinchOwnedBuf,
) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees exclusive mutable access.
        let this = unsafe { handles::exclusive::<Widget>(self_ptr) };
        // SAFETY: Caller guarantees `(arg_0_ptr, arg_0_len)` is valid UTF-8 span.
        let arg_0 = unsafe { __finch_str_from_parts(arg_0_ptr, arg_0_len) };
        let res = this.rename_and_bump(arg_0, arg_1);
        // SAFETY: `out_ret` is live, aligned and writable.
        unsafe { output::write(out_ret, __finch_into_owned_buf(res.into_bytes())) };
    })) {
        Ok(()) => {}
        Err(_) => std::process::abort(),
    }
}

/// # Safety
/// Consuming receiver transfers ownership of `Box::into_raw` handle once.
unsafe extern "C" fn __finch_rust_miri_Widget_into_inner_label(
    self_ptr: *mut u8,
    out_ret: *mut FinchOwnedBuf,
) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: Consuming receiver transfers ownership of `Box::into_raw` handle once.
        let this = unsafe { *handles::take::<Widget>(self_ptr) };
        let res = this.into_inner_label();
        // SAFETY: `out_ret` is live, aligned and writable.
        unsafe { output::write(out_ret, __finch_into_owned_buf(res.into_bytes())) };
    })) {
        Ok(()) => {}
        Err(_) => std::process::abort(),
    }
}

/// # Safety
/// Caller guarantees `err_ptr` points to a valid live `WidgetError`.
unsafe extern "C" fn __finch_rust_miri_WidgetError_code(err_ptr: *const u8) -> i32 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees live `WidgetError`.
        let err = unsafe { handles::shared::<WidgetError>(err_ptr) };
        err.code
    })) {
        Ok(val) => val,
        Err(_) => std::process::abort(),
    }
}

/// # Safety
/// Caller guarantees `(key_ptr, key_len)` and out-pointers satisfy `shim_gen.rs` contracts.
unsafe extern "C" fn __finch_rust_miri_lookup_result_opt(
    key_ptr: *const u8,
    key_len: usize,
    err_drops_ptr: *const AtomicUsize,
    out_ok_has: *mut u8,
    out_ok: *mut FinchOwnedBuf,
    out_err: *mut *mut u8,
) -> u8 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `(key_ptr, key_len)` is valid UTF-8 span.
        let key = unsafe { __finch_str_from_parts(key_ptr, key_len) };
        // SAFETY: Test harness passes valid `Arc::into_raw` pointer (reclaimed once here).
        let err_drops = unsafe { Arc::from_raw(err_drops_ptr) };
        let res: Result<Option<String>, WidgetError> = if key.is_empty() {
            Err(WidgetError {
                code: 400,
                drops: err_drops,
            })
        } else if key == "none" {
            Ok(None)
        } else if key == "empty" {
            Ok(Some(String::new()))
        } else {
            Ok(Some(format!("ok:{key}")))
        };

        match res {
            Ok(opt_v) => {
                if out_ok_has.is_null() {
                    std::process::abort();
                }
                let payload = opt_v.map(|v| __finch_into_owned_buf(v.into_bytes()));
                // SAFETY: Some selects a live, writable output.
                let has = unsafe { output::optional(out_ok, payload) };
                // SAFETY: Ok selects a live, writable tag.
                unsafe { output::write(out_ok_has, has) };
                0u8
            }
            Err(e) => {
                // SAFETY: `out_err` is live, aligned and writable.
                unsafe { output::write(out_err, Box::into_raw(Box::new(e)).cast::<u8>()) };
                1u8
            }
        }
    })) {
        Ok(val) => val,
        Err(_) => std::process::abort(),
    }
}

/// # Safety
/// Demonstrates `catch_unwind` guarding an `extern "C"` boundary without UB.
unsafe extern "C" fn __finch_rust_miri_boundary_catch_unwind(should_panic: u8) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if should_panic != 0 {
            panic!("simulated foreign panic");
        }
        42i32
    }))
    .unwrap_or(-999)
}

// ============================================================================
// Miri Tests (Stacked Borrows + Tree Borrows + Strict Provenance + Leak Check)
// ============================================================================

#[test]
fn miri_empty_null_spans_and_multibyte_utf8_round_trip() {
    // SAFETY: Null pointer with `len == 0` MUST be handled before `slice::from_raw_parts`.
    unsafe {
        let empty_bytes = __finch_bytes_from_parts(ptr::null(), 0);
        assert!(empty_bytes.is_empty());

        let empty_str = __finch_str_from_parts(ptr::null(), 0);
        assert!(empty_str.is_empty());

        // Non-empty embedded-NUL bytes and multibyte UTF-8 text.
        let raw = b"a\0b\0c";
        let bs = __finch_bytes_from_parts(raw.as_ptr(), raw.len());
        assert_eq!(bs, raw);

        let text = "café 🦀 finch";
        let s = __finch_str_from_parts(text.as_ptr(), text.len());
        assert_eq!(s, text);
    }
}

#[test]
fn miri_owned_buf_alloc_read_and_free_including_null_and_zero_cap() {
    // SAFETY: Mirrors exact C-ABI owned buffer transfer and `free_buf` lifecycle.
    unsafe {
        // 1. Empty `Vec::new()` has `cap == 0` and dangling non-null pointer.
        let empty_buf = __finch_into_owned_buf(Vec::new());
        assert_eq!(empty_buf.len, 0);
        assert_eq!(empty_buf.cap, 0);
        __finch_rust_miri_free_buf(empty_buf.ptr, empty_buf.len, empty_buf.cap);

        // 2. Null pointer with non-zero cap is safely ignored as a no-op.
        __finch_rust_miri_free_buf(ptr::null_mut(), 0, 16);
        __finch_rust_miri_free_buf(ptr::null_mut(), 0, 0);

        // 3. Non-empty heap buffer allocated, inspected, and freed cleanly (0 leaks).
        let payload = String::from("hello finch 🦀").into_bytes();
        let buf = __finch_into_owned_buf(payload);
        assert!(buf.cap >= buf.len && buf.len > 0 && !buf.ptr.is_null());
        let observed = __finch_str_from_parts(buf.ptr, buf.len);
        assert_eq!(observed, "hello finch 🦀");
        __finch_rust_miri_free_buf(buf.ptr, buf.len, buf.cap);
    }
}

#[test]
fn miri_opaque_handle_new_borrow_mut_borrow_and_drop_hook() {
    let widget_drops = Arc::new(AtomicUsize::new(0));
    let err_drops = Arc::new(AtomicUsize::new(0));

    // SAFETY: Follows exact opaque handle allocation, borrow, mut-borrow, and final drop protocol.
    unsafe {
        let mut ok_handle: *mut u8 = ptr::null_mut();
        let mut err_handle: *mut u8 = ptr::null_mut();

        let name = "alpha";
        let st = __finch_rust_miri_Widget_new(
            name.as_ptr(),
            name.len(),
            10,
            Arc::into_raw(Arc::clone(&widget_drops)),
            Arc::into_raw(Arc::clone(&err_drops)),
            &mut ok_handle,
            &mut err_handle,
        );
        assert_eq!(st, 0);
        assert!(!ok_handle.is_null());
        assert!(err_handle.is_null());

        // Shared borrow `&self`
        assert_eq!(__finch_rust_miri_Widget_read_count(ok_handle), 10);
        assert!(__finch_rust_miri_Widget_matches_bytes(
            ok_handle,
            b"alpha".as_ptr(),
            5
        ));
        // Empty byte slice with null pointer on `&self` method
        assert!(!__finch_rust_miri_Widget_matches_bytes(
            ok_handle,
            ptr::null(),
            0
        ));

        // Exclusive mutable borrow `&mut self` returning owned `String` buffer
        let next = "beta-🦀";
        let mut out_buf = MaybeUninit::<FinchOwnedBuf>::uninit();
        __finch_rust_miri_Widget_rename_and_bump(
            ok_handle,
            next.as_ptr(),
            next.len(),
            5,
            out_buf.as_mut_ptr(),
        );
        let buf = out_buf.assume_init();
        assert_eq!(__finch_str_from_parts(buf.ptr, buf.len), "beta-🦀:15");
        __finch_rust_miri_free_buf(buf.ptr, buf.len, buf.cap);

        assert_eq!(__finch_rust_miri_Widget_read_count(ok_handle), 15);

        // Drop through `TypeDesc::drop_hook` (exact ARC final-release bridge)
        let desc = __finch_rust_miri_Widget_type_desc();
        let hook = desc.drop_hook.unwrap();
        let mut payload_slot: *mut u8 = ok_handle;
        hook(ptr::addr_of_mut!(payload_slot).cast::<u8>());

        // Null payload and null inner handle must both be safe no-ops.
        hook(ptr::null_mut());
        let mut null_slot: *mut u8 = ptr::null_mut();
        hook(ptr::addr_of_mut!(null_slot).cast::<u8>());
        __finch_rust_miri_Widget_drop(ptr::null_mut());
    }

    assert_eq!(widget_drops.load(Ordering::SeqCst), 1);
    assert_eq!(err_drops.load(Ordering::SeqCst), 0);
}

#[test]
fn miri_opaque_handle_consuming_receiver_and_zst_lifecycle() {
    let widget_drops = Arc::new(AtomicUsize::new(0));
    let err_drops = Arc::new(AtomicUsize::new(0));

    // SAFETY: Consuming receiver transfers ownership once and drops `Widget` inside the shim.
    unsafe {
        let mut ok_handle: *mut u8 = ptr::null_mut();
        let mut err_handle: *mut u8 = ptr::null_mut();
        let label = "consumed";
        let st = __finch_rust_miri_Widget_new(
            label.as_ptr(),
            label.len(),
            7,
            Arc::into_raw(Arc::clone(&widget_drops)),
            Arc::into_raw(Arc::clone(&err_drops)),
            &mut ok_handle,
            &mut err_handle,
        );
        assert_eq!(st, 0);

        let mut out_buf = MaybeUninit::<FinchOwnedBuf>::uninit();
        __finch_rust_miri_Widget_into_inner_label(ok_handle, out_buf.as_mut_ptr());
        let buf = out_buf.assume_init();
        assert_eq!(__finch_str_from_parts(buf.ptr, buf.len), "consumed");
        __finch_rust_miri_free_buf(buf.ptr, buf.len, buf.cap);

        // Zero-sized opaque handle (`Box::into_raw` returns aligned dangling pointer).
        let zst_ptr = Box::into_raw(Box::new(ZeroSizedToken)).cast::<u8>();
        assert!(!zst_ptr.is_null());
        __finch_rust_miri_ZeroSizedToken_drop(zst_ptr);
        __finch_rust_miri_ZeroSizedToken_drop(ptr::null_mut());
    }

    assert_eq!(widget_drops.load(Ordering::SeqCst), 1);
    assert_eq!(err_drops.load(Ordering::SeqCst), 0);
}

#[test]
fn miri_result_and_result_option_out_pointers() {
    let widget_drops = Arc::new(AtomicUsize::new(0));
    let err_drops = Arc::new(AtomicUsize::new(0));

    // SAFETY: Exercises `Result::Err`, `Result::Ok(None)`, `Result::Ok(Some(""))`,
    // and `Result::Ok(Some("ok:..."))` out-pointer contracts under Miri.
    unsafe {
        // 1. `Widget::new("", 0)` -> `Err(WidgetError { code: -1 })` via null empty span.
        let mut ok_handle: *mut u8 = ptr::null_mut();
        let mut err_handle: *mut u8 = ptr::null_mut();
        let st = __finch_rust_miri_Widget_new(
            ptr::null(),
            0,
            0,
            Arc::into_raw(Arc::clone(&widget_drops)),
            Arc::into_raw(Arc::clone(&err_drops)),
            &mut ok_handle,
            &mut err_handle,
        );
        assert_eq!(st, 1);
        assert!(ok_handle.is_null());
        assert!(!err_handle.is_null());
        assert_eq!(__finch_rust_miri_WidgetError_code(err_handle), -1);
        __finch_rust_miri_WidgetError_drop(err_handle);

        // 2. `Result<Option<String>, WidgetError>` all 4 cases:
        let mut ok_has: u8 = 99;
        let mut ok_buf = MaybeUninit::<FinchOwnedBuf>::uninit();
        let mut err_ptr: *mut u8 = ptr::null_mut();

        // Err via empty null span
        let st_err = __finch_rust_miri_lookup_result_opt(
            ptr::null(),
            0,
            Arc::into_raw(Arc::clone(&err_drops)),
            &mut ok_has,
            ok_buf.as_mut_ptr(),
            &mut err_ptr,
        );
        assert_eq!(st_err, 1);
        assert_eq!(__finch_rust_miri_WidgetError_code(err_ptr), 400);
        __finch_rust_miri_WidgetError_drop(err_ptr);
        err_ptr = ptr::null_mut();

        // Ok(None) — `ok_buf` remains uninitialized and untouched!
        let k_none = "none";
        let st_none = __finch_rust_miri_lookup_result_opt(
            k_none.as_ptr(),
            k_none.len(),
            Arc::into_raw(Arc::clone(&err_drops)),
            &mut ok_has,
            ok_buf.as_mut_ptr(),
            &mut err_ptr,
        );
        assert_eq!(st_none, 0);
        assert_eq!(ok_has, 0);
        assert!(err_ptr.is_null());

        // Ok(Some("")) — empty owned buffer (`cap == 0`, dangling non-null ptr)
        let k_empty = "empty";
        let st_empty = __finch_rust_miri_lookup_result_opt(
            k_empty.as_ptr(),
            k_empty.len(),
            Arc::into_raw(Arc::clone(&err_drops)),
            &mut ok_has,
            ok_buf.as_mut_ptr(),
            &mut err_ptr,
        );
        assert_eq!(st_empty, 0);
        assert_eq!(ok_has, 1);
        let empty_b = ok_buf.assume_init();
        assert_eq!(empty_b.len, 0);
        assert_eq!(empty_b.cap, 0);
        __finch_rust_miri_free_buf(empty_b.ptr, empty_b.len, empty_b.cap);

        // Ok(Some("ok:finch")) — heap owned buffer
        let k_some = "finch";
        let st_some = __finch_rust_miri_lookup_result_opt(
            k_some.as_ptr(),
            k_some.len(),
            Arc::into_raw(Arc::clone(&err_drops)),
            &mut ok_has,
            ok_buf.as_mut_ptr(),
            &mut err_ptr,
        );
        assert_eq!(st_some, 0);
        assert_eq!(ok_has, 1);
        let some_b = ok_buf.assume_init();
        assert_eq!(__finch_str_from_parts(some_b.ptr, some_b.len), "ok:finch");
        __finch_rust_miri_free_buf(some_b.ptr, some_b.len, some_b.cap);
    }

    assert_eq!(widget_drops.load(Ordering::SeqCst), 0);
    assert_eq!(err_drops.load(Ordering::SeqCst), 2);
}

#[test]
fn miri_catch_unwind_across_extern_c_boundary() {
    // SAFETY: `catch_unwind` prevents Rust panics from unwinding across `extern "C"`.
    unsafe {
        assert_eq!(__finch_rust_miri_boundary_catch_unwind(0), 42);
        assert_eq!(__finch_rust_miri_boundary_catch_unwind(1), -999);
    }
}
// Use the exact source embedded in generated packages, including the
// pinned allocation kernel. No second model of its pointer operations.
use finch_abi::future as __finch_future_abi;
#[path = "../src/future_poll.rs"]
mod __finch_future;
#[path = "../src/future_slot.rs"]
mod __finch_future_slot;

#[test]
fn miri_async_shim_preserves_a_self_reference_and_late_waker() {
    use __finch_future_abi::{CANCELLED, FutureStep, PENDING, READY};
    use std::cell::Cell;
    use std::future::poll_fn;
    use std::rc::Rc;
    use std::sync::Mutex;
    use std::task::{Poll, Waker};

    struct Guard(Rc<Cell<usize>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }
    static LAST: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn notify(_task: u64, generation: u64) {
        LAST.store(generation as usize, Ordering::Release);
    }

    for (first, last) in [(0, 0), (1, 0), (1, 2)] {
        let mut output = MaybeUninit::<usize>::uninit();
        let mut frame = FutureStep {
            args: output.as_mut_ptr().cast(),
            state: ptr::null_mut(),
            task: 11,
            generation: first,
            wake: notify,
        };
        let starts = Cell::new(0);
        let drops = Rc::new(Cell::new(0));
        let saved = Arc::new(Mutex::<Option<Waker>>::new(None));
        let text = String::from("🐦");
        let borrowed = text.as_str();
        let result = frame.args.cast::<usize>();
        let create = || {
            starts.set(starts.get() + 1);
            let guard = Guard(drops.clone());
            let remote = saved.clone();
            async move {
                let local = [1usize, 2, 3];
                let part = &local[1..];
                let mut pending = true;
                poll_fn(|cx| {
                    if pending {
                        pending = false;
                        *remote.lock().unwrap() = Some(cx.waker().clone());
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                })
                .await;
                // SAFETY: The result slot belongs to this future until
                // completion. Neither cancellation branch reads its bytes.
                unsafe { output::write(result, borrowed.len() + part[0]) };
                drop(guard);
            }
        };
        // SAFETY: One allocation type and exclusive, stable slots throughout.
        let mut status = unsafe { __finch_future::poll(__finch_future::frame(&mut frame), create) };
        if first != 0 {
            assert_eq!(status, PENDING);
            assert!(!frame.state.is_null());
            assert_eq!(drops.get(), 0);
            let waker = saved.lock().unwrap().take().unwrap();
            waker.wake_by_ref();
            frame.generation = last;
            // SAFETY: Resume on the same owner with identical live borrows.
            status = unsafe { __finch_future::poll(__finch_future::frame(&mut frame), create) };
            // The future and its inputs are inaccessible to a retained waker.
            drop(text);
            LAST.store(0, Ordering::Release);
            std::thread::spawn(move || waker.wake()).join().unwrap();
            assert_eq!(LAST.load(Ordering::Acquire), first as usize);
        }
        assert!(frame.state.is_null());
        assert_eq!(starts.get(), 1);
        assert_eq!(drops.get(), 1);
        if last == 0 {
            assert_eq!(status, CANCELLED);
        } else {
            assert_eq!(status, READY);
            // SAFETY: READY above guarantees the result was initialized.
            assert_eq!(unsafe { output.assume_init() }, 6);
        }
    }
}
