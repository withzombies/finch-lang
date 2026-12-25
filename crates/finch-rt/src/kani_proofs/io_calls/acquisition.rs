//! Reach acquisition and lookup before testing the success side. No
//! missing recipient can take ownership of a newly created descriptor.
use crate::io::finch_io::*;
#[cfg(kani)]
use crate::io::{File, IoError, Listener, Socket};
use core::ptr::{dangling_mut, null, null_mut};

#[cfg(kani)]
fn no_accept(_: &Listener) -> Result<Socket, IoError> {
    panic!("accept on a missing listener")
}
#[cfg(kani)]
fn no_close(_: &Listener) {
    panic!("close on a missing listener")
}

fn missing_listener(omitted: bool) {
    let mut socket = dangling_mut();
    let mut error = dangling_mut();
    let output = if omitted { null_mut() } else { &raw mut socket };
    // SAFETY: Null denotes a missing listener. Sentinels in distinct
    // writable pointer slots are compared but never dereferenced.
    unsafe {
        assert!(
            rt_finch_listener_accept(null_mut(), output, &mut error) == IOERR_CLOSED,
            "missing listener takes priority over a missing result"
        );
        assert_eq!(rt_finch_listener_local_port(null_mut()), 0);
        let mut endpoint = dangling_mut();
        let text = if omitted {
            null_mut()
        } else {
            &raw mut endpoint
        };
        assert!(
            rt_finch_listener_local_endpoint(null_mut(), text, &mut error) == IOERR_CLOSED
                && endpoint == dangling_mut(),
            "a missing listener has no address"
        );
        rt_finch_listener_close(null_mut());
    }
    assert!(
        socket == dangling_mut() && error == dangling_mut(),
        "missing listener leaves both output slots unchanged"
    );
    #[cfg(kani)]
    {
        kani::cover!(omitted, "no listener or recipient");
        kani::cover!(!omitted, "missing listener with result storage");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::stub(crate::io::socket::Listener::accept, no_accept))]
#[cfg_attr(kani, kani::stub(crate::io::socket::Listener::close, no_close))]
pub(super) fn proof_io_absent_listener() {
    #[cfg(kani)]
    missing_listener(kani::any());
    #[cfg(not(kani))]
    {
        missing_listener(true);
        missing_listener(false);
    }
}

#[cfg(kani)]
fn no_bind(_: std::net::SocketAddr) -> Result<Listener, IoError> {
    panic!("bind without result storage")
}
#[cfg(kani)]
fn no_connect(_: &str) -> Result<Socket, IoError> {
    panic!("connect without result storage")
}
#[cfg(kani)]
fn no_host(_: &str, _: i64, _: i64) -> Result<Socket, IoError> {
    panic!("dial without result storage")
}

fn no_recipient(omitted_error: bool) {
    let mut error = dangling_mut();
    let message = if omitted_error {
        null_mut()
    } else {
        &raw mut error
    };
    // SAFETY: Null means an empty name or a declined result. There is
    // one writable error word when requested.
    unsafe {
        assert!(
            rt_finch_listener_bind(null(), null_mut(), message) == IOERR_OTHER,
            "a bound listener must have a recipient"
        );
        assert_eq!(
            rt_finch_socket_connect(null(), null_mut(), message),
            IOERR_OTHER
        );
        assert_eq!(
            rt_finch_socket_connect_host(null(), 443, 1, null_mut(), message),
            IOERR_OTHER
        );
    }
    assert!(
        error == dangling_mut(),
        "declined handle leaves error slot unchanged"
    );
    #[cfg(kani)]
    {
        kani::cover!(!omitted_error, "no recipient but writable error");
        kani::cover!(omitted_error, "both result and error declined");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::stub(crate::io::socket::Listener::bind, no_bind))]
#[cfg_attr(kani, kani::stub(crate::io::dial::connect_text, no_connect))]
#[cfg_attr(kani, kani::stub(crate::io::dial::connect_host, no_host))]
pub(super) fn proof_io_missing_destinations() {
    #[cfg(kani)]
    no_recipient(kani::any());
    #[cfg(not(kani))]
    {
        no_recipient(true);
        no_recipient(false);
    }
}

// A read-write attempt can lose permission. The fallback must use
// read-only flags and return the second error if the file disappeared.
#[cfg(kani)]
fn denied(path: impl AsRef<std::path::Path>, flags: i32, mode: u32) -> Result<File, IoError> {
    assert!(path.as_ref().as_os_str().is_empty());
    if flags == libc::O_RDWR {
        assert_eq!(mode, 0o644);
        Err(IoError::Os(libc::EACCES))
    } else {
        assert_eq!((flags, mode), (libc::O_RDONLY, 0));
        Err(IoError::Os(libc::ENOENT))
    }
}

#[cfg(kani)]
fn no_text(_: IoError) -> *mut finch_abi::BufferHeader {
    panic!("a missing file has its own status and no text")
}

fn open_empty(omitted: bool) {
    let mut file = dangling_mut();
    let mut error = dangling_mut();
    let output = if omitted { null_mut() } else { &raw mut file };
    let expected = if omitted {
        IOERR_OTHER
    } else {
        IOERR_NOT_FOUND
    };
    // SAFETY: Empty Finch paths are null. Distinct pointer slots stay
    // live for both attempts, and no sentinel owns a descriptor.
    unsafe {
        assert!(
            rt_finch_file_open(null(), output, &mut error) == expected,
            "open reports the final error or a missing recipient"
        );
        assert!(
            rt_finch_file_open_read_only(null(), output, &mut error) == expected,
            "read-only open requires a recipient and reports missing paths"
        );
        let expected = if omitted { IOERR_OTHER } else { IOERR_CLOSED };
        assert!(
            rt_finch_file_from_input(0, output, &mut error) == expected,
            "an input requires a recipient and exists"
        );
    }
    assert!(
        file == dangling_mut() && error == dangling_mut(),
        "missing path does not publish a handle or diagnostic string"
    );
    #[cfg(kani)]
    {
        kani::cover!(!omitted, "open falls back after permission failure");
        kani::cover!(omitted, "no place to return file");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::open, denied))]
#[cfg_attr(
    kani,
    kani::stub(crate::io::finch_io::call::dynamic_diagnostic, no_text)
)]
pub(super) fn proof_io_file_open() {
    #[cfg(kani)]
    open_empty(kani::any());
    #[cfg(not(kani))]
    {
        open_empty(true);
        // The native check uses the host's ENOENT for an empty path.
        #[cfg(all(test, not(miri)))]
        open_empty(false);
    }
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    proof_io_absent_listener();
    proof_io_missing_destinations();
    proof_io_file_open();
}
