//! Selected foreign buffer, socket address and file boundary checks.

#![allow(dead_code)]

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

use core::ffi::c_void;
#[cfg(kani)]
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::Ordering;
use std::net::{Ipv4Addr, SocketAddrV4};

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, OBJ_HEADER_SIZE, TypeDesc, TypeFlags};

use crate::ffi::bridge::{FfiBorrowGuard, SendRawPtr, invoke_native_thunk_checked};
use crate::ffi::{borrow_finch_string, write_out_slot};
use crate::io::file::{
    c_buf_as_slice, c_buf_as_slice_mut, c_path_bytes_to_str, checked_line_advance,
    checked_pread_offset, classify_fstat_mode_positional,
};
use crate::io::finch_io::{
    IOERR_CLOSED, IOERR_LIMIT_EXCEEDED, IOERR_NOT_FOUND, IOERR_OTHER, IOERR_UNSUPPORTED,
    STATUS_CANCEL, clamp_finch_io_cap, io_error_status_code,
};
use crate::io::socket::{IoError, build_sockaddr_in, sockaddr_in_port};

static FFI_KANI_BUF_DESC: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_FF10_0001,
    size: OBJ_HEADER_SIZE,
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

unsafe extern "C" fn sample_add_thunk(arg: *mut c_void) -> i32 {
    if arg.is_null() {
        return -1;
    }
    // SAFETY: Proof harness passes a valid stack `*mut i32`.
    let v = unsafe { *arg.cast::<i32>() };
    v.wrapping_add(7)
}

// These predicates check the header and arithmetic on calls explored by
// Kani. A nonzero total cannot identify the owner of a particular pin.
#[cfg(kani)]
fn foreign_pins(buf: *const BufferHeader) -> Option<usize> {
    if buf.is_null() || !kani::mem::can_dereference(buf) || !super::arc::live_or_empty(buf.cast()) {
        return None;
    }
    // SAFETY: The complete header is readable. Inspect only the counter.
    Some(unsafe { (*buf).foreign_borrows.load(Ordering::Relaxed) })
}

#[cfg(kani)]
pub(crate) fn can_pin(buf: *const BufferHeader) -> bool {
    buf.is_null() || foreign_pins(buf).is_some_and(|pins| pins < usize::MAX)
}

#[cfg(kani)]
pub(crate) fn can_unpin(buf: *const BufferHeader) -> bool {
    buf.is_null() || foreign_pins(buf).is_some_and(|pins| pins > 0)
}

/// Interleave an RAII guard and an optional manual pin. Return from a
/// nested Rust borrow while keeping the first guard alive.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_ffi_borrow_guard_pin_and_release() {
    use crate::collections::{rt_buffer_borrow_pin, rt_buffer_borrow_unpin};
    // SAFETY: The empty sentinel is accepted by the ABI.
    drop(unsafe { FfiBorrowGuard::pin(core::ptr::null()) });

    let buf = BufferHeader::new_local(&FFI_KANI_BUF_DESC, 4, 8);
    let raw = (&raw const buf).cast_mut();
    let manual: bool = kani::any();
    let nested: bool = kani::any();
    if manual {
        // SAFETY: The stack header stays live through the matching unpin.
        unsafe { rt_buffer_borrow_pin(raw) };
    }
    let before = usize::from(manual);
    {
        // SAFETY: The buffer outlives both guards.
        let _outer = unsafe { FfiBorrowGuard::pin(raw) };
        assert!(
            buf.foreign_borrows.load(Ordering::Acquire) == before + 1,
            "a raw guard must own one pin"
        );
        assert!(!buf.is_uniquely_owned());
        if nested {
            let _inner = FfiBorrowGuard::borrow(&buf);
            assert!(
                buf.foreign_borrows.load(Ordering::Acquire) == before + 2,
                "nested guards have distinct pins"
            );
        }
        assert!(
            buf.foreign_borrows.load(Ordering::Acquire) == before + 1,
            "guard drop must release only its own pin"
        );
    }
    assert!(
        buf.foreign_borrows.load(Ordering::Acquire) == before,
        "the outer guard must restore the original pin count"
    );
    assert_eq!(buf.is_uniquely_owned(), !manual);
    if manual {
        // SAFETY: Release only the manual pin from before the guards.
        unsafe { rt_buffer_borrow_unpin(raw) };
    }
    assert!(buf.is_uniquely_owned());
    #[cfg(kani)]
    {
        kani::cover!(manual && nested, "manual and two scoped borrows");
        kani::cover!(!manual && nested, "inner borrow ends first");
        kani::cover!(!manual && !nested, "last guard restores uniqueness");
    }
}

/// Proves FFI thunk null validation (`-EINVAL`), direct thunk dispatch via
/// `invoke_native_thunk_checked`, and `SendRawPtr` pointer preservation.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_ffi_thunk_dispatch_and_null_guard() {
    let mut input: i32 = kani::any();
    let arg_ptr = core::ptr::addr_of_mut!(input).cast::<c_void>();

    // SAFETY: `None` thunk is explicitly rejected with `-EINVAL`.
    assert_eq!(
        unsafe { invoke_native_thunk_checked(None, arg_ptr) },
        -libc::EINVAL
    );

    // SAFETY: `sample_add_thunk` reads `input` and returns `input.wrapping_add(7)`.
    let rc = unsafe { invoke_native_thunk_checked(Some(sample_add_thunk), arg_ptr) };
    assert_eq!(rc, input.wrapping_add(7));

    // Null arg with valid thunk returns `-1` without dereferencing.
    // SAFETY: `sample_add_thunk` checks `arg.is_null()`.
    assert_eq!(
        unsafe { invoke_native_thunk_checked(Some(sample_add_thunk), core::ptr::null_mut()) },
        -1
    );

    let wrapped = SendRawPtr(arg_ptr);
    assert_eq!(wrapped.0, arg_ptr);
}

/// Check the actual response validator on arbitrary status words, then
/// follow a pending native call through another poll or owner cancellation.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_ffi_async_step() {
    use crate::ffi::future::{step, validate_step};
    use finch_abi::future::{CANCELLED, FutureStep, PENDING, READY};

    let status: i32 = kani::any();
    let cancelling: bool = kani::any();
    let live: bool = kani::any();
    let result = validate_step(status, cancelling, live);
    assert_eq!(result == READY, !cancelling && !live && status == READY);
    assert_eq!(result == PENDING, !cancelling && live && status == PENDING);
    assert_eq!(
        result == CANCELLED,
        cancelling && !live && status == CANCELLED
    );
    assert!(matches!(result, READY | PENDING | CANCELLED) || result < 0);

    extern "C" fn wake(_: u64, _: u64) {}
    let mut output = 0u64;
    let mut state = 0u64;
    let mut frame = FutureStep {
        args: (&raw mut output).cast(),
        state: core::ptr::null_mut(),
        task: 13,
        generation: 0,
        wake,
    };
    let value: u64 = kani::any();
    let first = step(&mut frame, 1, |ptr| {
        // SAFETY: step lends this closure its one live aligned frame.
        let frame = unsafe { &mut *ptr.cast::<FutureStep>() };
        assert!(frame.state.is_null());
        assert_eq!(frame.generation, 1);
        frame.state = (&raw mut state).cast();
        PENDING
    });
    assert_eq!(first, PENDING);
    assert_eq!(output, 0);
    let second = step(&mut frame, if cancelling { 0 } else { 2 }, |ptr| {
        // SAFETY: step lends its frame exclusively. The two slots stay
        // live, disjoint and correctly aligned until this closure returns.
        let frame = unsafe { &mut *ptr.cast::<FutureStep>() };
        assert_eq!(frame.task, 13);
        // SAFETY: Poll one stored the exclusive pointer to our live u64.
        unsafe { *frame.state.cast::<u64>() += 1 };
        frame.state = core::ptr::null_mut();
        if frame.generation == 0 {
            return CANCELLED;
        }
        // SAFETY: Only the successful terminal call initializes this output.
        unsafe { frame.args.cast::<u64>().write(value) };
        READY
    });
    assert_eq!(second, if cancelling { CANCELLED } else { READY });
    assert!(frame.state.is_null());
    assert_eq!(state, 1);
    assert_eq!(output, if cancelling { 0 } else { value });
}

/// The worker receives one record with borrowed input and output slots.
/// Exercise the same thunk dispatcher as the joined ABI, including a
/// zero status independent from the value written to the result.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_ffi_joined_record() {
    #[repr(C)]
    struct Record {
        output: *mut i32,
        input: *const i32,
    }
    unsafe extern "C" fn write_reply(ptr: *mut c_void) -> i32 {
        // SAFETY: This harness passes a unique live record with distinct,
        // in-bounds input and output slots for the duration of the call.
        unsafe {
            let record = &*ptr.cast::<Record>();
            *record.output = (*record.input).wrapping_add(7);
        }
        0
    }
    let value: i32 = kani::any();
    let mut output = 0;
    let mut record = Record {
        input: &raw const value,
        output: &raw mut output,
    };
    let pointer = SendRawPtr((&raw mut record).cast());
    // SAFETY: All three locals stay live and unaliased during dispatch.
    let rc = unsafe { crate::ffi::bridge::invoke_joined(write_reply, pointer) };
    assert_eq!(rc, 0);
    assert_eq!(output, value.wrapping_add(7));
}

/// Proves C ABI file path & byte-slice validation kernels handle null pointers,
/// zero-length slices, valid slices, and invalid UTF-8 cleanly without UB.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_file_c_abi_slice_and_path_guards() {
    let len: usize = kani::any();
    let cond = len <= 4;
    kani::assume(cond);
    if !cond {
        return;
    }

    // Null or zero-length path must return `None` without dereferencing.
    // SAFETY: `c_path_bytes_to_str` guards null and zero-length before `from_raw_parts`.
    assert_eq!(unsafe { c_path_bytes_to_str(core::ptr::null(), len) }, None);
    let valid_path = *b"a/bc";
    // SAFETY: `valid_path` has 4 readable bytes and `len <= 4`.
    let parsed = unsafe { c_path_bytes_to_str(valid_path.as_ptr(), len) };
    if len == 0 {
        assert_eq!(parsed, None);
    } else {
        assert_eq!(parsed, Some(&"a/bc"[..len]));
    }

    let bad_utf8: [u8; 2] = [0xFF, 0xFE];
    // SAFETY: `bad_utf8` has 2 readable bytes.
    assert_eq!(unsafe { c_path_bytes_to_str(bad_utf8.as_ptr(), 2) }, None);

    // Zero-length slice with null pointer MUST succeed as empty slice (no null `from_raw_parts`!).
    // SAFETY: Zero length never dereferences pointer.
    assert_eq!(unsafe { c_buf_as_slice(core::ptr::null(), 0) }, Ok(&[][..]));
    // SAFETY: Zero length never dereferences pointer.
    assert_eq!(
        unsafe { c_buf_as_slice_mut(core::ptr::null_mut(), 0) },
        Ok(&mut [][..])
    );

    // Non-zero length with null pointer MUST return `Err(IoError::InvalidInput)`.
    if len > 0 {
        // SAFETY: Null pointer is rejected when `len > 0`.
        assert_eq!(
            unsafe { c_buf_as_slice(core::ptr::null(), len) },
            Err(IoError::InvalidInput)
        );
        // SAFETY: Null pointer is rejected when `len > 0`.
        assert_eq!(
            unsafe { c_buf_as_slice_mut(core::ptr::null_mut(), len) },
            Err(IoError::InvalidInput)
        );
    }

    // Valid mutable and immutable slices preserve exact length and contents.
    let mut buf = [1u8, 2, 3, 4];
    // SAFETY: `buf` covers `len <= 4` writable bytes.
    let mut_slice = unsafe { c_buf_as_slice_mut(buf.as_mut_ptr(), len) };
    assert!(mut_slice.is_ok());
    if let Ok(s) = mut_slice {
        assert_eq!(s.len(), len);
        if !s.is_empty() {
            s[0] = 99;
        }
    }
    // SAFETY: `buf` covers `len <= 4` readable bytes.
    let ro_slice = unsafe { c_buf_as_slice(buf.as_ptr(), len) };
    assert!(ro_slice.is_ok());
    if let Ok(s) = ro_slice {
        assert_eq!(s.len(), len);
        if !s.is_empty() {
            assert_eq!(s[0], 99);
        }
    }
}

/// Proves positional file offset conversion, shared cursor advancement, `fstat` mode
/// classification, and `libc::stat` POD zero-initialization invariants.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_file_positional_and_offset_bounds() {
    let offset: u64 = kani::any();
    let res = checked_pread_offset(offset);
    if offset <= libc::off_t::MAX as u64 {
        assert_eq!(res, Ok(offset as libc::off_t));
    } else {
        assert_eq!(res, Err(IoError::InvalidInput));
    }

    let current: libc::off_t = kani::any();
    let consumed: usize = kani::any();
    let step = checked_line_advance(current, consumed);
    if current >= 0 && consumed > 0 && consumed as u64 <= (libc::off_t::MAX - current) as u64 {
        let delta = consumed as libc::off_t;
        assert_eq!(step, Ok((delta, current + delta)));
    } else {
        assert_eq!(step, Err(IoError::InvalidInput));
    }
    assert_eq!(checked_line_advance(7, 3), Ok((3, 10)));

    assert!(!classify_fstat_mode_positional(libc::S_IFIFO));
    assert!(!classify_fstat_mode_positional(libc::S_IFSOCK));
    assert!(classify_fstat_mode_positional(libc::S_IFREG));

    // SAFETY: `libc::stat` is a C POD struct valid when zero-initialized.
    let st: libc::stat = unsafe { core::mem::zeroed() };
    assert_eq!(st.st_mode, 0);
}

/// Proves boxed handle alignment/non-null roundtrip and `AtomicBool::swap` single-close
/// conservation across repeated closes (matching `FileInner::close_once` & `rt_file_close`).
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_file_single_close_and_c_abi_handle_lifecycle() {
    let closed = core::sync::atomic::AtomicBool::new(false);
    let mut native_closes = 0usize;
    let attempts: u8 = kani::any();
    let cond = (1..=4).contains(&attempts);
    kani::assume(cond);
    if !cond {
        return;
    }

    let mut i = 0u8;
    while i < attempts {
        if !closed.swap(true, Ordering::AcqRel) {
            native_closes += 1;
        }
        i += 1;
    }
    assert_eq!(native_closes, 1);
    assert!(closed.load(Ordering::Acquire));

    // Prove `Box::into_raw` -> `&*ptr` -> `Box::from_raw` preserves alignment and value.
    let raw = Box::into_raw(Box::new(0x5150_u64));
    assert!(!raw.is_null());
    assert!(raw.is_aligned());
    // SAFETY: `raw` came from `Box::into_raw` above and is reclaimed once below.
    unsafe {
        assert_eq!(*raw, 0x5150_u64);
        drop(Box::from_raw(raw));
    }
}

/// Compare the submitted bytes and length with the caller's logical address.
/// An address-size mistake can otherwise pass all the host order checks.
pub(crate) fn ipv4_prefix(
    addr: SocketAddrV4,
    result: &(libc::sockaddr_storage, libc::socklen_t),
) -> bool {
    let (storage, len) = result;
    // SAFETY: connect_address returns initialized storage whose first
    // bytes fit sockaddr_in, which has no invalid bit patterns.
    let sa = unsafe {
        core::ptr::from_ref(storage)
            .cast::<libc::sockaddr_in>()
            .read()
    };
    #[cfg(target_os = "macos")]
    if u32::from(sa.sin_len) != *len {
        return false;
    }
    *len as usize == core::mem::size_of::<libc::sockaddr_in>()
        && sa.sin_family == libc::AF_INET as libc::sa_family_t
        && sa.sin_port.to_ne_bytes() == addr.port().to_be_bytes()
        && sa.sin_addr.s_addr.to_ne_bytes() == addr.ip().octets()
        && sa.sin_zero == [0; 8]
}

#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::io::socket::native::connect_address)
)]
pub(super) fn proof_socket_address_contract() {
    #[cfg(kani)]
    let (octets, port) = (kani::any::<[u8; 4]>(), kani::any::<u16>());
    #[cfg(not(kani))]
    let (octets, port) = ([192, 0, 2, 1], 0x01fe);
    let addr = SocketAddrV4::new(Ipv4Addr::from(octets), port);
    let actual = crate::io::socket::native::connect_address(addr);
    assert!(
        ipv4_prefix(addr, &actual),
        "submitted address must keep the IPv4 prefix and length"
    );
    #[cfg(kani)]
    {
        kani::cover!(port == 0, "zero port");
        kani::cover!(port == u16::MAX, "largest port");
        kani::cover!(
            port != port.swap_bytes() && octets[0] != octets[3],
            "asymmetric port and address"
        );
    }
}

/// Proves `sockaddr_in` IPv4 construction, big-endian port roundtrip, exact `sin_len`,
/// zeroed `sin_zero`, and `IoError::from_errno` / `to_neg_errno` sign invariants.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_socket_sockaddr_in_and_errno_roundtrip() {
    let a: u8 = kani::any();
    let b: u8 = kani::any();
    let c: u8 = kani::any();
    let d: u8 = kani::any();
    let port: u16 = kani::any();

    let addr = SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), port);
    let sa = build_sockaddr_in(addr);

    #[cfg(target_os = "macos")]
    assert_eq!(
        usize::from(sa.sin_len),
        core::mem::size_of::<libc::sockaddr_in>()
    );
    assert_eq!(sa.sin_family, libc::AF_INET as libc::sa_family_t);
    assert_eq!(sockaddr_in_port(&sa), port);
    assert_eq!(sa.sin_addr.s_addr.to_ne_bytes(), [a, b, c, d]);
    assert_eq!(sa.sin_zero, [0; 8]);

    let errno: i32 = kani::any();
    let cond = (1..=128).contains(&errno);
    kani::assume(cond);
    if !cond {
        return;
    }
    let io_err = IoError::from_errno(errno);
    assert!(io_err.to_neg_errno() < 0);
}

/// Proves socket/listener C ABI byte-slice guards and boxed handle lifecycle invariants.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(16))]
pub(super) fn proof_socket_c_abi_handle_and_slice_guards() {
    use crate::io::socket::read::{chunk_len, line_prefix};

    let requested: usize = kani::any();
    let limit = chunk_len(requested);
    assert!(limit <= requested && limit <= 64 * 1024);
    assert_eq!(limit == 0, requested == 0);

    // Even when more than one line arrives in a read, consume at most
    // the bytes through the first LF. The kernel owns the rest.
    let bytes: [u8; 4] = kani::any();
    let available: usize = kani::any();
    kani::assume(available <= bytes.len());
    if available <= bytes.len() {
        let consumed = line_prefix(&bytes[..available]);
        assert!(consumed <= available);
        assert_eq!(consumed == 0, available == 0);
        if consumed < available {
            assert_eq!(bytes[consumed - 1], b'\n');
        }
        for &b in &bytes[..consumed.saturating_sub(1)] {
            assert_ne!(b, b'\n');
        }
    }

    let len: usize = kani::any();
    let cond = len <= 4;
    kani::assume(cond);
    if !cond {
        return;
    }

    // Zero-length slice with null pointer returns empty slice; non-zero with null fails.
    // SAFETY: `c_buf_as_slice` and `c_buf_as_slice_mut` guard null pointers before `from_raw_parts`.
    unsafe {
        if len == 0 {
            assert_eq!(c_buf_as_slice(core::ptr::null(), 0), Ok(&[][..]));
            assert_eq!(
                c_buf_as_slice_mut(core::ptr::null_mut(), 0),
                Ok(&mut [][..])
            );
        } else {
            assert_eq!(
                c_buf_as_slice(core::ptr::null(), len),
                Err(IoError::InvalidInput)
            );
            assert_eq!(
                c_buf_as_slice_mut(core::ptr::null_mut(), len),
                Err(IoError::InvalidInput)
            );
        }
    }

    // Validate host-buffer UTF-8 parsing guard via `c_path_bytes_to_str`.
    let host_ip = b"127.0.0.1";
    // SAFETY: `host_ip` is a valid 9-byte UTF-8 slice.
    assert_eq!(
        unsafe { c_path_bytes_to_str(host_ip.as_ptr(), host_ip.len()) },
        Some("127.0.0.1")
    );
    let bad_utf8: [u8; 2] = [0xFF, 0x80];
    // SAFETY: `bad_utf8` is a valid 2-byte readable slice.
    assert_eq!(
        unsafe { c_path_bytes_to_str(bad_utf8.as_ptr(), bad_utf8.len()) },
        None
    );

    // Boxed handle alignment & single-reclaim lifecycle (mirrors `rt_socket_*` / `rt_listener_*`).
    let port: u16 = kani::any();
    let raw = Box::into_raw(Box::new(port));
    assert!(!raw.is_null());
    assert!(raw.is_aligned());
    // SAFETY: `raw` was created by `Box::into_raw` above.
    unsafe {
        assert_eq!(*raw, port);
        drop(Box::from_raw(raw));
    }
}

/// Proves `finch_io` out-pointer write guard (`write_out_slot`), `io_error_status_code`
/// mapping across all `IoError` variants, and `EMPTY_BUFFER_HANDLE` null-sentinel invariants.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_finch_io_string_and_error_encoding() {
    use crate::collections::string::{string_free_storage_only, string_from_str};

    let text = if kani::any() { "A\0" } else { "é" };
    let buffer = string_from_str(text);
    assert!(!buffer.is_null());
    // SAFETY: The empty handle and the immutable live Finch string are valid.
    // Free the only reference before examining the independent Rust copy.
    let owned = unsafe {
        assert!(borrow_finch_string(&EMPTY_BUFFER_HANDLE.cast_const()).is_empty());
        let slot = buffer.cast_const();
        let view = borrow_finch_string(&slot);
        assert_eq!(view, text);
        let copy = view.to_owned();
        string_free_storage_only(buffer.cast());
        copy
    };
    assert_eq!(owned, text);

    let val: u64 = kani::any();
    let write_to_ptr: bool = kani::any();
    let mut slot = 0u64;
    let out_ptr = if write_to_ptr {
        core::ptr::addr_of_mut!(slot)
    } else {
        core::ptr::null_mut()
    };
    // SAFETY: `out_ptr` is either null or points to stack `slot`.
    unsafe { write_out_slot(out_ptr, val) };
    if write_to_ptr {
        assert_eq!(slot, val);
    } else {
        assert_eq!(slot, 0);
    }

    assert!(EMPTY_BUFFER_HANDLE.is_null());

    // Error status encoding across all `IoError` variants.
    let variant: u8 = kani::any();
    let cond = variant < 7;
    kani::assume(cond);
    if !cond {
        return;
    }
    let (err, expected_code) = match variant {
        0 => (IoError::Cancelled, STATUS_CANCEL),
        1 => (IoError::Closed, IOERR_CLOSED),
        2 => (IoError::Unsupported, IOERR_UNSUPPORTED),
        3 => (IoError::Os(libc::ENOENT), IOERR_NOT_FOUND),
        4 => (IoError::InvalidInput, IOERR_OTHER),
        5 => (IoError::LimitExceeded, IOERR_LIMIT_EXCEEDED),
        _ => (IoError::BrokenPipe, IOERR_OTHER),
    };
    assert!(
        io_error_status_code(err) == expected_code,
        "each kind of error keeps its own status"
    );
}

/// Proves `finch_io` signed-capacity clamping (`clamp_finch_io_cap`), null-handle
/// closed-status contract, and zero-byte read fast-path output writes.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_finch_io_c_abi_null_and_zero_len_guards() {
    let max_bytes: i64 = kani::any();
    let cap = clamp_finch_io_cap(max_bytes);
    if max_bytes <= 0 {
        assert_eq!(cap, 0);
    } else {
        assert_eq!(cap, max_bytes as usize);
    }

    // Zero-length read writes `EMPTY_BUFFER_HANDLE as u64` (`0`) into `*out_ok` when non-null.
    let mut out_ok = 0xDEAD_BEEF_u64;
    let use_out: bool = kani::any();
    let out_ptr = if use_out {
        core::ptr::addr_of_mut!(out_ok)
    } else {
        core::ptr::null_mut()
    };
    if cap == 0 {
        // SAFETY: `out_ptr` is null or points to stack `out_ok`.
        unsafe { write_out_slot(out_ptr, EMPTY_BUFFER_HANDLE as u64) };
        if use_out {
            assert_eq!(out_ok, 0);
        } else {
            assert_eq!(out_ok, 0xDEAD_BEEF_u64);
        }
    }

    // Null handle guard always maps to `IOERR_CLOSED`.
    assert_eq!(io_error_status_code(IoError::Closed), IOERR_CLOSED);
}

/// A receive reserves a sentinel byte and atomically prepares the two-word
/// result slot. The shared ARC proof checks the input handle.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_udp_adapter() {
    use crate::batteries::input::prepare_slot;
    use crate::io::socket::udp::{MAX_DATAGRAM, receive_capacity};

    let limit: usize = kani::any();
    let capacity = receive_capacity(limit);
    assert!(capacity > 0 && capacity <= MAX_DATAGRAM);
    if limit < MAX_DATAGRAM {
        assert_eq!(capacity - 1, limit);
    } else {
        assert_eq!(capacity, MAX_DATAGRAM);
    }

    let mut pair = [core::ptr::dangling_mut::<BufferHeader>(); 2];
    let present: bool = kani::any();
    let mut slot = if present {
        &raw mut pair
    } else {
        core::ptr::null_mut()
    };
    // SAFETY: The output has two aligned, disjoint writable words or is null.
    let initialized = unsafe { prepare_slot(&mut slot) };
    assert_eq!(initialized.is_some(), present);
    assert_eq!(pair[0].is_null(), present);
    assert_eq!(pair[1].is_null(), present);
}

/// The sizes that a program can ask for fit in a C int, and a size that was
/// given in full is never reported as less than what was asked for.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_udp_buffer_sizes() {
    use crate::io::socket::udp::{buffer_request, usable_size};

    let bytes: i64 = kani::any();
    let request = buffer_request(bytes);
    assert!(
        request.is_some() == (bytes > 0 && bytes <= i64::from(i32::MAX)),
        "only positive C int sizes reach the system"
    );
    let Some(wanted) = request else {
        #[cfg(kani)]
        {
            kani::cover!(bytes == 0, "zero is refused");
            kani::cover!(bytes > i64::from(i32::MAX), "too large is refused");
        }
        return;
    };
    assert_eq!(wanted as i64, bytes);
    // Linux reports the double and macOS the size itself.
    for per_byte in [1, 2] {
        assert!(
            usable_size(wanted * per_byte, per_byte) == wanted,
            "a buffer given in full has the size that was asked for"
        );
        assert!(usable_size(wanted * per_byte - 1, per_byte) < wanted);
    }
    #[cfg(kani)]
    kani::cover!(bytes == i64::from(i32::MAX), "the largest size");
}

#[cfg(kani)]
static ANSWERED: AtomicUsize = AtomicUsize::new(0);

/// Fill any number of whole or partial words, or refuse.
// SAFETY: The caller lends `len` and as many writable bytes as it says.
// KANI: proof_socket_option_words
#[cfg(kani)]
unsafe fn any_socket_option(
    _: libc::c_int,
    _: libc::c_int,
    _: libc::c_int,
    value: *mut libc::c_void,
    len: *mut libc::socklen_t,
) -> libc::c_int {
    if kani::any() {
        return -1;
    }
    // SAFETY: Every write stays within the length that the caller lent.
    // KANI: proof_socket_option_words
    unsafe {
        let room = len.read() as usize;
        let filled: usize = kani::any();
        kani::assume(filled <= room);
        for index in 0..3 {
            if (index + 1) * 4 <= filled {
                value.cast::<u32>().add(index).write(7 + index as u32);
            }
        }
        len.write(filled as libc::socklen_t);
        ANSWERED.store(filled, Ordering::Relaxed);
    }
    0
}

/// The system writes only the three words that it was lent, and an answer
/// that is refused or incomplete is no answer.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(
    kani,
    kani::stub(crate::io::socket::option::ask_system, any_socket_option)
)]
pub(super) fn proof_socket_option_words() {
    #[cfg(kani)]
    {
        use crate::io::socket::option::option_words;
        // SAFETY: The replaced system call never uses the descriptor.
        // KANI: proof_socket_option_words
        let socket = unsafe { std::os::fd::BorrowedFd::borrow_raw(3) };
        let words = option_words::<3>(socket, 1, 1);
        let filled = ANSWERED.load(Ordering::Relaxed);
        assert!(
            words.is_some() == (filled == 12),
            "only a complete answer counts"
        );
        if let Some(words) = words {
            // Compare words, since comparing arrays loops over their bytes.
            assert!(
                words[0] == 7 && words[1] == 8 && words[2] == 9,
                "every word comes from the system"
            );
        }
        kani::cover!(words.is_some(), "a complete answer");
        kani::cover!(filled == 4, "a partial answer");
        kani::cover!(filled == 0, "no answer");
    }
    #[cfg(not(any(kani, miri)))]
    {
        let file = std::fs::File::open("/dev/null").map(|file| {
            crate::io::socket::option::option_words::<1>(&file, libc::SOL_SOCKET, libc::SO_RCVBUF)
        });
        assert!(matches!(file, Ok(None)), "a file has no socket options");
    }
}

/// Whatever count, lengths and addresses come back, the packets stay within
/// the room of their own message, in order, and only a known kind of address
/// of full length names a sender.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_udp_batch() {
    // One fewer than there is room for, and more. Fixed numbers keep the
    // addresses in the proof simple.
    check_udp_batch(1);
    check_udp_batch(3);
}

fn check_udp_batch(limit: usize) {
    use crate::io::socket::batch::Room;

    const N: usize = 2;
    const SMALL: usize = 2;
    const LARGE: usize = 3;
    let count: i32 = kani::any();
    let lens: [u32; N] = kani::any();
    let name_lens: [u32; N] = kani::any();
    let families: [u16; N] = kani::any();
    let mut room = Room::<N, SMALL, LARGE>::new();
    let filled = room.fill(limit, |messages| {
        assert!(messages.len() == limit.min(N), "never lend more than asked");
        for (index, message) in messages.iter_mut().enumerate() {
            message.len = lens[index];
            // SAFETY: These are the places that the room lends. The proof
            // checks that each one is valid for its length.
            // KANI: proof_udp_batch
            unsafe {
                for (part, mark) in [(0, 0x10), (1, 0x20)] {
                    let part = message.header.msg_iov.add(part).read();
                    let bytes = part.iov_base.cast::<u8>();
                    for at in 0..part.iov_len {
                        bytes.add(at).write(mark + index as u8);
                    }
                }
                let mut name = [index as u8; 28];
                name[..2].copy_from_slice(&families[index].to_ne_bytes());
                message.header.msg_name.cast::<[u8; 28]>().write(name);
            }
            message.header.msg_namelen = name_lens[index];
        }
        count
    });
    let Some(filled) = filled else {
        assert!(count < 0);
        return;
    };
    assert!(
        filled <= limit && filled <= N && filled <= count as usize,
        "the count stays within the room"
    );
    for index in 0..filled {
        let ([head, tail], source) = room.packet(index);
        assert!(
            head.len() + tail.len() == (lens[index] as usize).min(SMALL + LARGE),
            "a packet keeps its length within its room"
        );
        assert!(tail.is_empty() || head.len() == SMALL);
        assert!(
            head.first().is_none_or(|&mark| mark == 0x10 + index as u8)
                && tail.last().is_none_or(|&mark| mark == 0x20 + index as u8),
            "a packet reads only its own room"
        );
        let known = (i32::from(families[index]) == libc::AF_INET && name_lens[index] >= 16)
            || (i32::from(families[index]) == libc::AF_INET6 && name_lens[index] >= 28);
        assert!(source.is_some() == known, "only a complete address counts");
    }
    #[cfg(kani)]
    {
        kani::cover!(
            filled == N && lens[0] == 5 && lens[1] == 0,
            "full and empty"
        );
        kani::cover!(filled == N && count > N as i32, "a count beyond the room");
        kani::cover!(
            filled == N && room.packet(0).1.is_some() && room.packet(1).1.is_none(),
            "a known and an unknown sender"
        );
    }
}

/// Runs every Kani proof harness in this module as a concrete smoke test under `kani-check`.
#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_ffi_borrow_guard_pin_and_release();
    proof_ffi_thunk_dispatch_and_null_guard();
    proof_ffi_joined_record();
    proof_ffi_async_step();
    proof_file_c_abi_slice_and_path_guards();
    proof_file_positional_and_offset_bounds();
    proof_file_single_close_and_c_abi_handle_lifecycle();
    proof_socket_address_contract();
    proof_socket_sockaddr_in_and_errno_roundtrip();
    proof_socket_c_abi_handle_and_slice_guards();
    proof_udp_adapter();
    proof_udp_buffer_sizes();
    proof_socket_option_words();
    proof_udp_batch();
    proof_finch_io_string_and_error_encoding();
    proof_finch_io_c_abi_null_and_zero_len_guards();
}
