extern crate self as finch_target;

std::thread_local! {
    static DROPS: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
}

impl Drop for Handle {
    fn drop(&mut self) {
        DROPS.set(DROPS.get() + 1);
    }
}

// Kani 0.68 panics on the std::panic::catch_unwind intrinsic. Model the
// non-panicking path only, executing the original closure exactly once.
#[cfg(kani)]
#[allow(unused_imports)]
use std::panic::catch_unwind as catch_boundary;
#[cfg(kani)]
#[allow(dead_code)]
fn run_boundary<F: FnOnce() -> R + std::panic::UnwindSafe, R>(f: F) -> std::thread::Result<R> {
    Ok(f())
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub(catch_boundary, run_boundary))]
#[cfg_attr(not(kani), test)]
fn proof_generated_handle_calls() {
    #[cfg(kani)]
    run_handles(kani::any(), kani::any());
    #[cfg(not(kani))]
    for route in 0..=3 {
        run_handles(route, 23);
    }
}

fn run_handles(route: u8, value: u32) {
    DROPS.set(0);
    let mut handle = __finch_rust_audit_Handle_new(value);
    // SAFETY: The handle is live, every borrow ends before the next, and
    // one of the two consuming calls or final release runs exactly once.
    unsafe {
        assert!(__finch_rust_audit_read_arg(handle) == value);
        __finch_rust_audit_Handle_set(handle, !value);
        assert!(__finch_rust_audit_Handle_read(handle) == !value);
        __finch_rust_audit_set_arg(handle, value);
        let mut result = !value;
        assert!(__finch_rust_audit_maybe(1, handle, &mut result) == 1 && result == value);
        assert!(__finch_rust_audit_maybe(0, core::ptr::null(), core::ptr::null_mut()) == 0);
        match route % 4 {
            0 => {
                assert!(__finch_rust_audit_Handle_finish(handle) == value);
            }
            1 => {
                assert!(__finch_rust_audit_finish_arg(handle) == value);
            }
            2 => __finch_rust_audit_Handle_drop(handle),
            _ => __finch_rust_audit_Handle_drop_hook(core::ptr::from_mut(&mut handle).cast()),
        }
    }
    assert!(DROPS.get() == 1, "handle must drop exactly once");
    #[cfg(kani)]
    {
        kani::cover!(route % 4 == 0, "consuming receiver");
        kani::cover!(route % 4 == 1, "consuming argument");
        kani::cover!(route % 4 == 2, "direct drop");
        kani::cover!(route % 4 == 3, "ARC drop");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(kani, kani::stub(catch_boundary, run_boundary))]
#[cfg_attr(not(kani), test)]
fn proof_generated_spans_and_outputs() {
    #[cfg(kani)]
    run_spans(kani::any(), kani::any());
    #[cfg(not(kani))]
    for route in 0..=2 {
        run_spans(route, 0xff);
    }
}

fn run_spans(route: u8, byte: u8) {
    use core::mem::MaybeUninit;
    let text = [byte & 127];
    let other = [!text[0]];
    let route = route % 3;
    let data: &[u8] = match route {
        0 => &[],
        1 => &other,
        _ => &text,
    };
    let mut error = 0;
    let mut tag = 2;
    let mut out = MaybeUninit::new(FinchOwnedBuf {
        ptr: core::ptr::null_mut(),
        len: 0,
        cap: 0,
    });
    // SAFETY: All spans stay live. Read only the returned arm's storage,
    // then hand back each allocation once before reusing the output.
    unsafe {
        let equal = __finch_rust_audit_input(text.as_ptr(), 1, data.as_ptr(), data.len());
        assert!(equal == (route == 2));
        let status = __finch_rust_audit_output(
            text.as_ptr(),
            1,
            data.as_ptr(),
            data.len(),
            &mut tag,
            out.as_mut_ptr(),
            &mut error,
        );
        assert!(status == u8::from(route == 0));
        assert!(error == if route == 0 { 7 } else { 0 });
        assert!(tag == [2, 0, 1][usize::from(route)]);
        if route == 2 {
            let record = out.assume_init();
            assert!(record.len == 1 && *record.ptr == text[0]);
            __finch_rust_audit_free_buf(record.ptr, record.len, record.cap);
        } else {
            let untouched = out.assume_init();
            assert!(untouched.ptr.is_null() && untouched.len == 0 && untouched.cap == 0);
        }
        __finch_rust_audit_bytes(other.as_ptr(), 1, out.as_mut_ptr());
        let record = out.assume_init();
        assert!(record.len == 1 && *record.ptr == other[0]);
        __finch_rust_audit_free_buf(record.ptr, record.len, record.cap);
    }
    #[cfg(kani)]
    {
        kani::cover!(route == 0, "error leaves presence untouched");
        kani::cover!(route == 1, "None leaves output untouched");
        kani::cover!(route == 2 && text[0] == 0, "Some includes NUL");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub(catch_boundary, run_boundary))]
#[cfg_attr(not(kani), test)]
fn proof_generated_async_entry() {
    #[cfg(kani)]
    run_async(kani::any(), kani::any());
    #[cfg(not(kani))]
    for generation in [0, 1] {
        run_async(generation, 29);
    }
}

fn run_async(generation: u64, value: u32) {
    use __finch_future_abi::{CANCELLED, FutureStep, READY};
    extern "C" fn wake(_: u64, _: u64) {}
    let mut out = !value;
    let mut frame = FutureStep {
        args: core::ptr::from_mut(&mut out).cast(),
        state: core::ptr::null_mut(),
        task: 1,
        generation,
        wake,
    };
    DROPS.set(0);
    let handle = __finch_rust_audit_Handle_new(value);
    // SAFETY: Transfer the box once. The frame owns distinct, live result storage.
    let status = unsafe { __finch_rust_audit_finish_async(&mut frame, handle) };
    assert!(status == if generation == 0 { CANCELLED } else { READY });
    assert!(out == if generation == 0 { !value } else { value });
    assert!(frame.state.is_null());
    assert!(
        DROPS.get() == 1,
        "entry cancellation must consume the transferred box"
    );
    frame.args = core::ptr::null_mut();
    // SAFETY: This second call has no output or argument storage.
    let empty = unsafe { __finch_rust_audit_empty_async(&mut frame) };
    assert!(empty == status && frame.state.is_null());
    #[cfg(kani)]
    {
        kani::cover!(generation == 0, "cancel before poll");
        kani::cover!(generation != 0, "immediate completion");
    }
}
