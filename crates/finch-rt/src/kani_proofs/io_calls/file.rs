//! Check one operation per fresh typed file. Native fixtures observe a
//! real shared descriptor offset. The bounded OS model offers one line,
//! accepts a one-byte write and consumes the descriptor at close.
#![cfg_attr(test, allow(clippy::unwrap_used))]

use super::*;
use crate::collections::string::{string_as_str, string_from_str};
#[cfg(not(kani))]
use crate::io::File;
use finch_abi::{BufferHeader, ObjHeader};

#[cfg(kani)]
mod os {
    use crate::io::{File, IoError};
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

    pub(super) const FD: i32 = 41;
    struct Device {
        offset: AtomicUsize,
        closed: AtomicBool,
    }
    static DEVICE: Device = Device {
        offset: AtomicUsize::new(0),
        closed: AtomicBool::new(false),
    };

    pub(super) fn position() -> usize {
        DEVICE.offset.load(Relaxed)
    }

    pub(super) fn read(file: &File) -> Result<Option<String>, IoError> {
        assert!(!file.is_closed());
        assert_eq!(DEVICE.offset.swap(2, Relaxed), 0);
        Ok(Some(String::from("A")))
    }

    pub(super) fn read_closed(file: &File) -> Result<Option<String>, IoError> {
        assert!(file.is_closed());
        Err(IoError::Closed)
    }

    pub(super) fn write(file: &File, bytes: &[u8]) -> Result<(), IoError> {
        assert!(!file.is_closed());
        assert!(bytes == b"A", "write borrows all delivered bytes");
        assert_eq!(DEVICE.offset.fetch_add(1, Relaxed), 0);
        Ok(())
    }

    pub(super) fn close(fd: std::os::fd::OwnedFd) {
        use std::os::fd::IntoRawFd;
        // Consume the simulated descriptor without exposing it to libc.
        assert_eq!(fd.into_raw_fd(), FD);
        assert!(
            !DEVICE.closed.swap(true, Relaxed),
            "close the descriptor at most once"
        );
    }
}

struct Cursor {
    #[cfg(not(kani))]
    observer: std::fs::File,
}

impl Cursor {
    fn position(&mut self) -> usize {
        #[cfg(kani)]
        {
            os::position()
        }
        #[cfg(not(kani))]
        {
            std::io::Seek::stream_position(&mut self.observer).unwrap() as usize
        }
    }
}

fn fixture() -> (File, Cursor) {
    #[cfg(kani)]
    let (fd, cursor) = (os::FD, Cursor {});
    #[cfg(not(kani))]
    let (fd, cursor) = {
        use std::io::{Seek, Write};
        use std::os::fd::IntoRawFd;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"A\n").unwrap();
        file.rewind().unwrap();
        let observer = file.try_clone().unwrap();
        (file.into_raw_fd(), Cursor { observer })
    };
    // SAFETY: Transfer the sole descriptor. In Kani the new descriptor
    // belongs to the simulated device and is consumed by os::close.
    (unsafe { File::from_raw_fd(fd) }, cursor)
}

/// # Safety
/// The fixture owns the only handle and has no outstanding borrows.
unsafe fn release_file(file: *mut ObjHeader) {
    // SAFETY: Drop the only handle. In Kani, reclaim the exact payload
    // and fixed allocation without exploring unrelated ARC worklists.
    unsafe {
        #[cfg(not(kani))]
        crate::arc::rt_rc_dec(file);
        #[cfg(kani)]
        {
            assert_eq!(
                (*file).strong_count(core::sync::atomic::Ordering::Relaxed),
                1
            );
            let desc = (*file).desc();
            let payload = file.cast::<u8>().add(desc.payload_offset);
            let boxed = crate::arc::rt_handle::read_payload_word::<File>(payload);
            drop(Box::from_raw(boxed));
            crate::arc::header::dealloc_fixed_object(file, desc);
        }
    }
}

/// # Safety
/// The nonempty string has a single unborrowed claim.
unsafe fn release_string(text: *mut BufferHeader) {
    // SAFETY: Only the fixture retains this string.
    unsafe {
        assert!((*text).is_uniquely_owned());
        #[cfg(kani)]
        crate::collections::string::string_free_storage_only(text.cast());
        #[cfg(not(kani))]
        crate::arc::rt_rc_dec(text.cast());
    }
}

fn deliver(omitted: bool) {
    let (source, mut cursor) = fixture();
    let file = new_handle(&FILE, source);
    let mut result = dangling_mut();
    let mut error = dangling_mut();
    let output = if omitted { null_mut() } else { &raw mut result };
    #[cfg(kani)]
    let before = crate::arc::total_allocations();
    // SAFETY: One local file claim remains live throughout. The two
    // selected destinations are distinct and writable. Release the
    // returned string exactly once when requested.
    unsafe {
        assert!(
            rt_finch_file_read_line(file, output, &mut error) == STATUS_OK,
            "a declined line is still read"
        );
        assert_eq!(error, dangling_mut());
        #[cfg(kani)]
        assert!(
            crate::arc::total_allocations() - before == usize::from(!omitted),
            "only a requested line allocates a Finch result"
        );
        if omitted {
            assert_eq!(result, dangling_mut());
        } else {
            assert!(
                !result.is_null() && result != dangling_mut(),
                "a successful read publishes its line"
            );
            assert!(
                string_as_str(result) == "A",
                "the published line must preserve its bytes"
            );
            release_string(result);
        }
        assert!(
            cursor.position() == 2,
            "declining a line still advances the file offset"
        );
        release_file(file);
    }
    #[cfg(kani)]
    {
        kani::cover!(omitted, "consumed a declined line");
        kani::cover!(!omitted, "delivered an owned line");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::read_line, os::read))]
#[cfg_attr(kani, kani::stub(crate::io::file::close_descriptor, os::close))]
pub(super) fn proof_io_file_delivery() {
    #[cfg(kani)]
    deliver(kani::any());
    #[cfg(not(kani))]
    {
        deliver(true);
        deliver(false);
    }
}

fn write(omitted: bool) {
    let (source, mut cursor) = fixture();
    let file = new_handle(&FILE, source);
    let line = string_from_str("A");
    let mut error = dangling_mut();
    let mut receipt = u64::MAX;
    let out = if omitted {
        null_mut()
    } else {
        &raw mut receipt
    };
    // SAFETY: Lend the file and text through the write. The optional
    // receipt and error point at disjoint writable words.
    unsafe {
        assert!(
            rt_finch_file_write_all(file, line, out, &mut error) == STATUS_OK,
            "a borrowed line can be written"
        );
        assert!(
            receipt == if omitted { u64::MAX } else { 0 } && error == dangling_mut(),
            "write publishes Void only"
        );
        assert!(
            cursor.position() == 1,
            "declining a write receipt still writes the data"
        );
        release_string(line);
        release_file(file);
    }
    #[cfg(kani)]
    {
        kani::cover!(omitted, "write without receipt");
        kani::cover!(!omitted, "write with receipt");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::write_all, os::write))]
#[cfg_attr(kani, kani::stub(crate::io::file::close_descriptor, os::close))]
pub(super) fn proof_io_file_write() {
    #[cfg(kani)]
    write(kani::any());
    #[cfg(not(kani))]
    {
        write(true);
        write(false);
    }
}

fn close(repeat: bool) {
    let (source, _) = fixture();
    let file = new_handle(&FILE, source.clone());
    let mut result = dangling_mut();
    let mut error = dangling_mut();
    // SAFETY: Close does not consume the file claim. Both destinations
    // remain live through the read attempt. Finally release that claim.
    unsafe {
        rt_finch_file_close(file);
        assert!(
            source.is_closed() && source.native_close_count() == 1,
            "explicit close retires the descriptor immediately"
        );
        if repeat {
            rt_finch_file_close(file);
            assert_eq!(source.native_close_count(), 1);
        }
        assert!(
            rt_finch_file_read_line(file, &mut result, &mut error) == IOERR_CLOSED,
            "a closed file cannot publish a line"
        );
        assert!(
            result == dangling_mut() && error == dangling_mut(),
            "closed file preserves both destinations"
        );
        release_file(file);
    }
    #[cfg(kani)]
    {
        kani::cover!(repeat, "close twice through the handle");
        kani::cover!(!repeat, "close observed through the alias");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::read_line, os::read_closed))]
#[cfg_attr(kani, kani::stub(crate::io::file::close_descriptor, os::close))]
pub(super) fn proof_io_file_close() {
    #[cfg(kani)]
    close(kani::any());
    #[cfg(not(kani))]
    {
        close(true);
        close(false);
    }
}

// In this sequential model no worker sleeps on the native condition
// variable. Exercise real admission, all drop paths and the close counter.
#[cfg(kani)]
fn no_sleepers(_: &std::sync::Mutex<()>, _: &std::sync::Condvar) {}

fn check_leases(close_first: bool, stream_first: bool) {
    let (file, _) = fixture();
    let stream = file.try_stream().unwrap().unwrap();
    let reader = file.independent().unwrap();
    assert!(
        matches!(file.try_stream(), Ok(None)),
        "only one shared stream permit"
    );
    if close_first {
        file.close();
        assert!(matches!(file.try_stream(), Err(crate::io::IoError::Closed)));
        assert_eq!(
            file.native_close_count(),
            0,
            "never retire two live operations"
        );
    }
    let (first, last) = if stream_first {
        (stream, reader)
    } else {
        (reader, stream)
    };
    drop(first);
    file.close();
    file.close();
    assert!(matches!(
        file.independent(),
        Err(crate::io::IoError::Closed)
    ));
    assert!(
        file.native_close_count() == 0,
        "keep the last operation alive"
    );
    drop(last);
    assert!(
        file.native_close_count() == 1,
        "last operation retires the closed file"
    );
    file.close();
    assert_eq!(file.native_close_count(), 1);
    #[cfg(kani)]
    {
        kani::cover!(close_first && stream_first, "close then cursor then reader");
        kani::cover!(
            close_first && !stream_first,
            "close then reader then cursor"
        );
        kani::cover!(
            !close_first && stream_first,
            "cursor then close then reader"
        );
        kani::cover!(
            !close_first && !stream_first,
            "reader then close then cursor"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::io::file::close_descriptor, os::close))]
#[cfg_attr(kani, kani::stub(crate::io::file::lease::notify, no_sleepers))]
pub(super) fn proof_io_file_leases() {
    #[cfg(kani)]
    check_leases(kani::any(), kani::any());
    #[cfg(not(kani))]
    for i in 0..4 {
        check_leases(i & 1 != 0, i & 2 != 0);
    }
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    proof_io_file_delivery();
    proof_io_file_write();
    proof_io_file_close();
    proof_io_file_leases();
}

#[cfg(not(kani))]
#[test]
fn writes_binary_even_without_a_receipt() {
    use std::io::{Read, Seek};
    let (source, mut cursor) = fixture();
    let bytes = [0xff, 0];
    let input = alloc_finch_u8_array(&bytes);
    let mut error = dangling_mut();
    // SAFETY: Keep the input live for the write. The error slot is
    // writable. Both owned claims are consumed exactly once.
    unsafe {
        let file = new_handle(&FILE, source);
        assert_eq!(
            rt_finch_file_write_bytes(file, input.cast(), null_mut(), &mut error),
            STATUS_OK
        );
        assert_eq!(error, dangling_mut());
        crate::arc::rt_rc_dec(input.cast());
        release_file(file);
    }
    cursor.observer.rewind().unwrap();
    let mut actual = [0u8; 2];
    cursor.observer.read_exact(&mut actual).unwrap();
    assert_eq!(actual, bytes);
}
