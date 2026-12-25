//! Drive the exported Finch I/O calls themselves. A null resource must
//! fail before I/O and before either destination is touched.
mod acquisition;
#[cfg(any(kani, all(test, not(miri))))]
mod file;

use crate::arc::rt_handle::new_handle;
use crate::io::finch_io::*;
#[cfg(kani)]
use crate::io::{File, FileReader, IoError, Socket};
use core::ptr::{dangling_mut, null, null_mut};
#[cfg(kani)]
use std::borrow::Cow;

// The machine is never allowed to issue native I/O in these cases.
// Reaching a stub is a proof failure, even if no output was requested.
#[cfg(kani)]
fn no_file_line(_: &File) -> Result<Option<String>, IoError> {
    panic!("absent file read line")
}
#[cfg(kani)]
fn no_file_read(_: &File, _: &mut [u8]) -> Result<usize, IoError> {
    panic!("absent file read")
}
#[cfg(kani)]
fn no_file_write(_: &File, _: &[u8]) -> Result<(), IoError> {
    panic!("absent file write")
}
#[cfg(kani)]
fn no_file_reader(_: &File) -> Result<FileReader, IoError> {
    panic!("absent file reader")
}
#[cfg(kani)]
fn no_file_reader_at(_: &File, _: u64) -> Result<FileReader, IoError> {
    panic!("absent file reader at an offset")
}
#[cfg(kani)]
fn no_file_metadata(_: &File) -> Result<[u8; 27], IoError> {
    panic!("absent file metadata")
}
#[cfg(kani)]
fn no_file_size(_: &File) -> Result<u64, IoError> {
    panic!("absent file size")
}
#[cfg(kani)]
fn no_file_close(_: &File) {
    panic!("absent file close")
}

fn absent_file(omitted: bool) {
    let mut value = dangling_mut();
    let mut error = dangling_mut();
    let mut reader = dangling_mut();
    let mut count = u64::MAX;
    let output = if omitted { null_mut() } else { &raw mut value };
    // SAFETY: Null denotes a missing file. The optional result slots are
    // distinct live words, marked by non-owning sentinels.
    unsafe {
        assert!(
            rt_finch_file_read_line(null_mut(), output, &mut error) == IOERR_CLOSED,
            "missing file cannot produce a line"
        );
        assert_eq!(
            rt_finch_file_read_all(null_mut(), output, &mut error),
            IOERR_CLOSED
        );
        assert!(
            rt_finch_file_reader(null_mut(), &mut reader, &mut error) == IOERR_CLOSED,
            "a missing file cannot create an independent reader"
        );
        let offset = if omitted { i64::MIN } else { 0 };
        assert!(
            rt_finch_file_reader_at(null_mut(), offset, &mut reader, &mut error) == IOERR_CLOSED,
            "a missing file takes priority over a wrong offset"
        );
        assert!(
            rt_finch_file_size(null_mut(), &mut count, &mut error) == IOERR_CLOSED,
            "a missing file has no size"
        );
        assert!(
            rt_finch_file_metadata(null_mut(), output, &mut error) == IOERR_CLOSED,
            "a missing file has no metadata"
        );
        assert_eq!(
            rt_finch_file_write_all(null_mut(), null(), &mut count, &mut error),
            IOERR_CLOSED
        );
        let limit = if omitted { i64::MAX } else { 0 };
        assert!(
            rt_finch_reader_read_bytes(null_mut(), limit, &mut value, &mut error) == IOERR_CLOSED,
            "missing reader takes priority over an empty read"
        );
        assert_eq!(
            rt_finch_reader_read_line(null_mut(), &mut value, &mut error),
            IOERR_CLOSED
        );
        rt_finch_file_close(null_mut());
    }
    assert!(
        value == dangling_mut()
            && error == dangling_mut()
            && reader == dangling_mut()
            && count == u64::MAX,
        "missing file must leave both output slots unchanged"
    );
    #[cfg(kani)]
    {
        kani::cover!(omitted, "missing file without result storage");
        kani::cover!(!omitted, "missing file preserves existing result");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::read_line, no_file_line))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::read, no_file_read))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::write_all, no_file_write))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::reader, no_file_reader))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::reader_at, no_file_reader_at))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::size, no_file_size))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::metadata, no_file_metadata))]
#[cfg_attr(kani, kani::stub(crate::io::file::File::close, no_file_close))]
#[cfg_attr(
    kani,
    kani::stub(crate::io::file::FileReader::read_line_view, no_reader_line)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::io::file::FileReader::read_chunk, no_reader_chunk)
)]
pub(super) fn proof_io_absent_file() {
    #[cfg(kani)]
    absent_file(kani::any());
    #[cfg(not(kani))]
    {
        absent_file(true);
        absent_file(false);
    }
}

#[cfg(kani)]
fn no_socket_line<'a>(_: &Socket, _: &'a mut [u8; 4096]) -> Result<Cow<'a, str>, IoError> {
    panic!("absent socket line")
}
#[cfg(kani)]
fn no_socket_read(_: &Socket, _: &mut [u8]) -> Result<usize, IoError> {
    panic!("absent socket read")
}
#[cfg(kani)]
fn no_socket_write(_: &Socket, _: &[u8]) -> Result<(), IoError> {
    panic!("absent socket write")
}
#[cfg(kani)]
fn no_peer(_: &Socket) -> Result<std::net::SocketAddr, IoError> {
    panic!("absent socket peer")
}
#[cfg(kani)]
fn no_look(_: &Socket) -> bool {
    panic!("absent socket look")
}
#[cfg(kani)]
fn no_unconfirmed(_: &Socket) -> u32 {
    panic!("absent socket bytes")
}
#[cfg(kani)]
fn no_socket_reset(_: &Socket) {
    panic!("absent socket reset")
}
#[cfg(kani)]
fn no_socket_finish(_: &Socket) -> Result<(), IoError> {
    panic!("absent socket finish")
}
#[cfg(kani)]
fn no_socket_close(_: &Socket) {
    panic!("absent socket close")
}

fn absent_socket(limit: i64) {
    let mut value = dangling_mut();
    let mut error = dangling_mut();
    let mut count = u64::MAX;
    // SAFETY: Every input is a null sentinel. No output owns a claim.
    unsafe {
        assert!(
            rt_finch_socket_read(null_mut(), limit, &mut value, &mut error) == IOERR_CLOSED,
            "missing socket takes priority over an empty read"
        );
        assert_eq!(
            rt_finch_socket_read_line(null_mut(), &mut value, &mut error),
            IOERR_CLOSED
        );
        assert_eq!(
            rt_finch_socket_read_byte(null_mut(), &mut count, &mut error),
            IOERR_CLOSED
        );
        assert_eq!(
            rt_finch_socket_write_all(null_mut(), null(), &mut count, &mut error),
            IOERR_CLOSED
        );
        assert!(
            rt_finch_socket_finish(null_mut(), &mut count, &mut error) == IOERR_CLOSED,
            "a missing socket has no direction to end"
        );
        assert_eq!(
            rt_finch_socket_peer_endpoint(null_mut(), &mut value, &mut error),
            IOERR_CLOSED
        );
        assert!(
            !rt_finch_socket_is_quiet(null_mut()),
            "a missing socket is not ready for reuse"
        );
        assert_eq!(
            rt_finch_socket_unconfirmed(null_mut()),
            0,
            "a missing socket has sent nothing"
        );
        rt_finch_socket_close(null_mut());
        rt_finch_socket_reset(null_mut());
    }
    assert!(
        value == dangling_mut() && error == dangling_mut() && count == u64::MAX,
        "missing socket must leave both output slots unchanged"
    );
    #[cfg(kani)]
    {
        kani::cover!(limit == 0, "missing socket and zero limit");
        kani::cover!(limit == i64::MAX, "missing socket rejects a large limit");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::stub(crate::io::socket::Socket::read_line, no_socket_line))]
#[cfg_attr(kani, kani::stub(crate::io::socket::Socket::read, no_socket_read))]
#[cfg_attr(
    kani,
    kani::stub(crate::io::socket::Socket::write_all, no_socket_write)
)]
#[cfg_attr(kani, kani::stub(crate::io::socket::Socket::peer_addr, no_peer))]
#[cfg_attr(kani, kani::stub(crate::io::socket::Socket::is_quiet, no_look))]
#[cfg_attr(
    kani,
    kani::stub(crate::io::socket::Socket::unconfirmed, no_unconfirmed)
)]
#[cfg_attr(kani, kani::stub(crate::io::socket::Socket::close, no_socket_close))]
#[cfg_attr(kani, kani::stub(crate::io::socket::Socket::reset, no_socket_reset))]
#[cfg_attr(kani, kani::stub(crate::io::socket::Socket::finish, no_socket_finish))]
pub(super) fn proof_io_absent_socket() {
    #[cfg(kani)]
    absent_socket(kani::any());
    #[cfg(not(kani))]
    {
        absent_socket(0);
        absent_socket(i64::MAX);
    }
}

#[cfg(kani)]
fn no_reader_line(_: &mut FileReader) -> Result<Option<Cow<'_, str>>, IoError> {
    panic!("busy reader consumed a line")
}
#[cfg(kani)]
fn no_reader_chunk(_: &mut FileReader, _: usize) -> Result<&[u8], IoError> {
    panic!("busy reader consumed bytes")
}

fn reader_request(limit: i64, omitted: bool) {
    // A live reader handle contains None while its original reader is
    // on the stack of another operation. This is not a null handle.
    let reader = new_handle(&READER, ReaderSlot::new(None));
    let mut value = dangling_mut();
    // SAFETY: The reader handle is live and the only selected
    // output points to a writable pointer word.
    unsafe {
        let out = if omitted { null_mut() } else { &raw mut value };
        let status = rt_finch_reader_read_bytes(reader, limit, out, null_mut());
        assert!(
            status == if limit <= 0 { STATUS_OK } else { IOERR_OTHER },
            "only a nonpositive read can bypass a busy reader"
        );
        assert!(
            value
                == if limit <= 0 && !omitted {
                    null_mut()
                } else {
                    dangling_mut()
                },
            "only a requested empty result can clear its slot"
        );
        release_reader(reader);
    }
    #[cfg(kani)]
    {
        kani::cover!(
            !omitted && limit == 0 && value.is_null(),
            "empty reader result"
        );
        kani::cover!(omitted && limit == i64::MIN, "declined negative limit");
        kani::cover!(limit == i64::MAX && !value.is_null(), "busy reader");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::io::file::FileReader::read_chunk, no_reader_chunk)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::io::finch_io::call::dynamic_diagnostic, unexpected_format)
)]
pub(super) fn proof_io_reader_limits() {
    #[cfg(kani)]
    reader_request(kani::any(), kani::any());
    #[cfg(not(kani))]
    for limit in [i64::MIN, 0, 1, i64::MAX] {
        reader_request(limit, false);
        reader_request(limit, true);
    }
}

/// # Safety
/// The fixture owns the only claim on this empty reader slot.
unsafe fn release_reader(reader: *mut finch_abi::ObjHeader) {
    // SAFETY: No cursor or other live reference survives the fixture.
    unsafe {
        assert_eq!(
            (*reader).strong_count(core::sync::atomic::Ordering::Relaxed),
            1
        );
        #[cfg(not(kani))]
        crate::arc::rt_rc_dec(reader);
        #[cfg(kani)]
        {
            // The fixture owns the only reference and no cursor. Free
            // the actual box and backing allocation without modeling
            // the scheduler's general-purpose ARC teardown worklist.
            let desc = (*reader).desc();
            let payload = reader.cast::<u8>().add(desc.payload_offset);
            let boxed = crate::arc::rt_handle::read_payload_word::<ReaderSlot>(payload);
            drop(Box::from_raw(boxed));
            crate::arc::header::dealloc_fixed_object(reader, desc);
        }
    }
}

// Unit errors must take the fixed spelling path. Failing here both
// enforces that boundary and keeps formatting machinery out of this
// proof. The native differential test checks payload formatting.
#[cfg(kani)]
fn unexpected_format(_: IoError) -> *mut finch_abi::BufferHeader {
    panic!("a busy reader must not format a dynamic payload")
}

// A busy positive read in reader_limits already declines the message.
// Here the caller asks for the diagnostic, with or without a line slot.
const BUSY: &[u8] = b"not ready";

fn busy_reader_error(decline_line: bool, index: usize) {
    let reader = new_handle(&READER, ReaderSlot::new(None));
    let mut value = dangling_mut();
    let mut message = null_mut();
    let line = if decline_line {
        null_mut()
    } else {
        &raw mut value
    };
    // SAFETY: Borrow a live busy handle and distinct writable words.
    // The returned diagnostic must survive the last reader claim.
    unsafe {
        assert!(
            rt_finch_reader_read_line(reader, line, &mut message) == IOERR_OTHER,
            "busy is a recoverable reader error"
        );
        assert_eq!(value, dangling_mut());
        assert!(
            !message.is_null(),
            "a requested reader diagnostic must be published"
        );
        release_reader(reader);
        assert!((*message).is_uniquely_owned());
        let bytes = crate::collections::string::string_as_str(message).as_bytes();
        assert!(
            bytes.len() == BUSY.len(),
            "a busy diagnostic has exactly ten bytes"
        );
        assert!(
            bytes[index] == BUSY[index],
            "the diagnostic names the actual reader error"
        );
        #[cfg(kani)]
        {
            kani::cover!(
                decline_line && index == 0,
                "error returned without a line slot"
            );
            kani::cover!(
                !decline_line && index == BUSY.len() - 1,
                "owned diagnostic leaves the line slot untouched"
            );
            crate::collections::string::string_free_storage_only(message.cast());
        }
        #[cfg(not(kani))]
        crate::arc::rt_rc_dec(message.cast());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(crate::io::file::FileReader::read_line_view, no_reader_line)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::io::finch_io::call::dynamic_diagnostic, unexpected_format)
)]
pub(super) fn proof_io_reader_error() {
    #[cfg(kani)]
    {
        let index = usize::from(kani::any::<u8>());
        kani::assume(index < BUSY.len());
        busy_reader_error(kani::any(), index);
    }
    #[cfg(not(kani))]
    for index in 0..BUSY.len() {
        busy_reader_error(true, index);
        busy_reader_error(false, index);
    }
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    acquisition::smoke();
    #[cfg(all(test, not(miri)))]
    file::smoke();
    proof_io_absent_file();
    proof_io_absent_socket();
    proof_io_reader_limits();
    proof_io_reader_error();
}

#[test]
fn io_entry_calls() {
    smoke();
}
